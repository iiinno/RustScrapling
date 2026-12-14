//! Speculative HTTP + Browser hedged requests (#93).
//!
//! When host history (or a daemon re-probe hint) indicates that HTTP is likely
//! to return a thin JavaScript shell or fail, the ladder launches HTTP and the
//! browser concurrently under a bounded concurrency permit cap, returning the
//! first usable result and cancelling the other in-flight request.

use crate::{
    content, content_defect, content_metrics, domain, effective_auto_http_tier_budget, escalatable,
    note_failure, overall_timeout_error, tier_name, FetchError, FetchErrorKind, FetchResponse,
    FetchTier, Fetcher, TierAttempt, TierAttemptTrace, TierStats, WafVendor, DEADLINE_TIER_HTTP,
};
use rustscrapling_http::HttpRequest;
use std::time::{Duration, Instant};

/// Default cap on concurrent speculative HTTP + Browser hedged requests (#93).
pub const DEFAULT_MAX_SPECULATIVE_HEDGES: usize = 2;

/// Environment variable overriding `FetchOptions::max_speculative_hedges` for
/// runtime A/B hedging comparisons (#93).
pub const MAX_SPECULATIVE_HEDGES_ENV: &str = "RUSTSCRAPLING_MAX_SPECULATIVE_HEDGES";

/// Upper bound applied when parsing [`MAX_SPECULATIVE_HEDGES_ENV`] to avoid
/// allocating an excessive number of semaphore permits (#93).
pub const MAX_SPECULATIVE_HEDGES_CAP: usize = 16;

/// Parse a raw [`MAX_SPECULATIVE_HEDGES_ENV`] value into a bounded hedge limit (#93).
///
/// - `None`, empty/whitespace, or unparseable values fall back to
///   [`DEFAULT_MAX_SPECULATIVE_HEDGES`].
/// - `"0"`, `"false"`, `"off"`, or `"no"` (case-insensitive) return `0`
///   (disables speculative HTTP + Browser hedging).
/// - Valid `usize` values are clamped to [`MAX_SPECULATIVE_HEDGES_CAP`].
pub fn parse_max_speculative_hedges(raw: Option<&str>) -> usize {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_MAX_SPECULATIVE_HEDGES;
    };
    if trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("no")
    {
        return 0;
    }
    match trimmed.parse::<usize>() {
        Ok(n) => n.min(MAX_SPECULATIVE_HEDGES_CAP),
        Err(_) => DEFAULT_MAX_SPECULATIVE_HEDGES,
    }
}

/// Read [`MAX_SPECULATIVE_HEDGES_ENV`] and return the resolved speculative hedge cap (#93).
pub fn env_max_speculative_hedges() -> usize {
    parse_max_speculative_hedges(std::env::var(MAX_SPECULATIVE_HEDGES_ENV).ok().as_deref())
}

pub(crate) enum TierOutcome {
    Done {
        response: FetchResponse,
        is_2xx: bool,
        ms: u64,
    },
    ThinHttp {
        visible: usize,
        response: FetchResponse,
        ms: u64,
    },
    ThinBrowser {
        visible: usize,
        response: FetchResponse,
        ms: u64,
    },
    DefinitiveNon2xx(FetchResponse),
    Fatal {
        error: FetchError,
        ms: u64,
    },
    Escalatable {
        error: FetchError,
        ms: u64,
    },
}

fn push_attempt(
    attempts: &mut Vec<TierAttempt>,
    tier_attempts: &mut Vec<TierAttemptTrace>,
    tier: FetchTier,
    ms: u64,
    kind: &str,
    deadline: Option<&str>,
) {
    attempts.push(TierAttempt {
        tier: tier_name(tier).into(),
        ms,
        kind: kind.into(),
    });
    tier_attempts.push(TierAttemptTrace {
        tier,
        outcome: kind.into(),
        deadline: deadline.map(str::to_owned),
        elapsed_ms: ms,
    });
}

pub(crate) enum HedgeResult {
    Finished(Box<Result<FetchResponse, FetchError>>),
    Continue(&'static [FetchTier]),
}

impl Fetcher {
    /// Whether host history indicates HTTP is likely to return thin or
    /// insufficient content and should be hedged with the browser tier (#93).
    pub async fn should_hedge_browser(&self, url: &str) -> bool {
        let Ok(domain) = domain(url) else {
            return false;
        };
        let mut map = self.learned.lock().await;
        let entry = match map.get(&domain) {
            Some(entry) if entry.expires > Instant::now() => entry,
            Some(_) => {
                map.remove(&domain);
                return false;
            }
            None => return false,
        };
        let http = entry.tiers.get(&FetchTier::Http);
        let browser_ok = entry
            .tiers
            .get(&FetchTier::Browser)
            .is_some_and(|s| s.successes > 0)
            || entry
                .tiers
                .get(&FetchTier::Headed)
                .is_some_and(|s| s.successes > 0);
        let http_failed = http.is_some_and(|s| s.failures > 0);
        let http_rate = http.map_or(0.0, TierStats::success_rate);
        (browser_ok && http_rate < 0.8) || (http_failed && http_rate < 0.5)
    }

    /// Like [`Fetcher::fetch_from`], additionally allowing a caller with its
    /// own host history (such as the daemon re-probing a browser-learned host)
    /// to request speculative HTTP + Browser hedging when starting at HTTP (#93).
    pub async fn fetch_from_hedged(
        &self,
        request: HttpRequest,
        start: FetchTier,
        hedge_browser: bool,
    ) -> Result<FetchResponse, FetchError> {
        let host = domain(&request.url)?;
        if start == FetchTier::Auto {
            return self.fetch(request, FetchTier::Auto).await;
        }
        let mut request = request;
        let fingerprint = self.effective_fingerprint();
        fingerprint.apply_to_http_request(&mut request);
        let _ = self.apply_limitbreak_playbook(&host, &mut request);
        let mut tried_alternate: Option<String> = None;
        if request.method == "GET" && request.body.is_none() {
            if let Some(learned_id) = self.learned_alternate(&request.url).await {
                if let Some(mut resp) = self
                    .try_learned_alternate(&request, &host, &learned_id)
                    .await
                {
                    if resp.fingerprint.is_none() {
                        resp.fingerprint = Some(fingerprint.metadata());
                    }
                    return Ok(resp);
                }
                tried_alternate = Some(learned_id);
            }
        }
        self.fetch_auto_internal(request, start, hedge_browser, tried_alternate.as_deref())
            .await
    }

    pub(crate) fn classify_attempt(
        &self,
        request: &HttpRequest,
        choice: FetchTier,
        ms: u64,
        result: Result<FetchResponse, FetchError>,
    ) -> TierOutcome {
        match result {
            Ok(response) => {
                if request.method == "HEAD" {
                    let is_2xx = (200..300).contains(&response.status);
                    return TierOutcome::Done {
                        response,
                        is_2xx,
                        ms,
                    };
                }
                let Some(error) = content_defect(
                    response.status,
                    &response.headers,
                    &response.body,
                    response.tier,
                    &response.final_url,
                ) else {
                    let is_2xx = (200..300).contains(&response.status);
                    let metrics = if is_2xx && self.options.detect_blocks {
                        content_metrics(&response.headers, &response.body, &response.final_url)
                    } else {
                        None
                    };
                    let thin = metrics.is_some_and(|(visible, threshold)| visible < threshold);
                    if thin
                        && choice == FetchTier::Http
                        && self.browser.is_some()
                        && content::has_executable_script(&String::from_utf8_lossy(&response.body))
                    {
                        let visible = metrics.map_or(0, |(v, _)| v);
                        return TierOutcome::ThinHttp {
                            visible,
                            response,
                            ms,
                        };
                    }
                    if thin {
                        let visible = metrics.map_or(0, |(v, _)| v);
                        return TierOutcome::ThinBrowser {
                            visible,
                            response,
                            ms,
                        };
                    }
                    return TierOutcome::Done {
                        response,
                        is_2xx,
                        ms,
                    };
                };
                if !(200..300).contains(&response.status) && error.kind != FetchErrorKind::Blocked {
                    return TierOutcome::DefinitiveNon2xx(response);
                }
                if error.kind == FetchErrorKind::Blocked && !self.options.detect_blocks {
                    return TierOutcome::Done {
                        response,
                        is_2xx: false,
                        ms,
                    };
                }
                if !escalatable(&error, self.options.detect_blocks) {
                    return TierOutcome::Fatal { error, ms };
                }
                TierOutcome::Escalatable { error, ms }
            }
            Err(err) => {
                if !escalatable(&err, self.options.detect_blocks) {
                    return TierOutcome::Fatal { error: err, ms };
                }
                TierOutcome::Escalatable { error: err, ms }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn try_hedged_http_browser(
        &self,
        request: &HttpRequest,
        waf_vendor: &mut Option<WafVendor>,
        first_error: &mut Option<FetchError>,
        later_errors: &mut Vec<String>,
        attempts: &mut Vec<TierAttempt>,
        tier_attempts: &mut Vec<TierAttemptTrace>,
        best_thin: &mut Option<(usize, FetchResponse, FetchTier, u64)>,
        force_hedge: bool,
        overall_budget: Duration,
        overall_deadline: tokio::time::Instant,
    ) -> Option<HedgeResult> {
        let eligible = self.browser.is_some()
            && request.method == "GET"
            && request.body.is_none()
            && self.options.detect_blocks
            && self.options.max_speculative_hedges > 0
            && (force_hedge || self.should_hedge_browser(&request.url).await);
        if !eligible {
            return None;
        }
        let Ok(permit) = self.speculative_permits.clone().try_acquire_owned() else {
            return None;
        };

        let http_budget =
            effective_auto_http_tier_budget(overall_budget, true, self.options.http_tier_timeout)
                .min(overall_deadline.saturating_duration_since(tokio::time::Instant::now()));
        let http_deadline = tokio::time::Instant::now() + http_budget;
        let http_started = Instant::now();
        let browser_started = Instant::now();
        let mut http_fut = Box::pin(async {
            let mut waf = None;
            let res = match tokio::time::timeout_at(
                http_deadline,
                self.attempt_http_with_warmup(request, &mut waf),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(FetchError::new(
                    FetchErrorKind::Timeout,
                    format!("HTTP tier timed out after {}ms", http_budget.as_millis()),
                    "increase --timeout",
                )
                .with_deadline(DEADLINE_TIER_HTTP.to_owned())),
            };
            (res, waf, http_started.elapsed().as_millis() as u64)
        });
        let initial_browser_waf = *waf_vendor;
        let mut browser_fut = Box::pin(async {
            let mut waf = initial_browser_waf;
            let res = match tokio::time::timeout_at(
                overall_deadline,
                self.attempt_within(
                    request,
                    FetchTier::Browser,
                    &mut waf,
                    Some(overall_deadline),
                ),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(overall_timeout_error(overall_budget)),
            };
            (res, waf, browser_started.elapsed().as_millis() as u64)
        });

        enum FirstDone {
            Http(Result<FetchResponse, FetchError>, Option<WafVendor>, u64),
            Browser(Result<FetchResponse, FetchError>, Option<WafVendor>, u64),
        }

        let first = tokio::select! {
            (res, waf, ms) = &mut http_fut => FirstDone::Http(res, waf, ms),
            (res, waf, ms) = &mut browser_fut => FirstDone::Browser(res, waf, ms),
        };

        match first {
            FirstDone::Http(http_res, http_waf, http_ms) => {
                if let Some(vendor) = http_waf {
                    *waf_vendor = Some(vendor);
                }
                let http_outcome =
                    self.classify_attempt(request, FetchTier::Http, http_ms, http_res);
                if http_waf.is_some() && initial_browser_waf.is_none() {
                    drop(browser_fut);
                    drop(permit);
                    match http_outcome {
                        TierOutcome::Done {
                            response,
                            is_2xx,
                            ms,
                        } => {
                            if is_2xx {
                                self.record_outcome(&request.url, FetchTier::Http, true, ms)
                                    .await;
                            }
                            return Some(HedgeResult::Finished(Box::new(Ok(response))));
                        }
                        TierOutcome::DefinitiveNon2xx(response) => {
                            return Some(HedgeResult::Finished(Box::new(Ok(response))));
                        }
                        TierOutcome::Fatal { mut error, ms } => {
                            push_attempt(
                                attempts,
                                tier_attempts,
                                FetchTier::Http,
                                ms,
                                error.kind.as_str(),
                                error.deadline.as_deref(),
                            );
                            error.attempts = attempts.clone();
                            return Some(HedgeResult::Finished(Box::new(Err(error))));
                        }
                        TierOutcome::ThinHttp {
                            visible,
                            response,
                            ms,
                        }
                        | TierOutcome::ThinBrowser {
                            visible,
                            response,
                            ms,
                        } => {
                            push_attempt(
                                attempts,
                                tier_attempts,
                                FetchTier::Http,
                                ms,
                                "thin",
                                None,
                            );
                            *best_thin = Some((visible, response, FetchTier::Http, ms));
                        }
                        TierOutcome::Escalatable { error, ms } => {
                            push_attempt(
                                attempts,
                                tier_attempts,
                                FetchTier::Http,
                                ms,
                                error.kind.as_str(),
                                error.deadline.as_deref(),
                            );
                            self.record_outcome(&request.url, FetchTier::Http, false, ms)
                                .await;
                            note_failure(first_error, later_errors, FetchTier::Http, error);
                        }
                    }
                    return Some(HedgeResult::Continue(
                        &[FetchTier::Browser, FetchTier::Headed][..],
                    ));
                }

                match http_outcome {
                    TierOutcome::Done {
                        response,
                        is_2xx,
                        ms,
                    } => {
                        drop(browser_fut);
                        drop(permit);
                        if is_2xx {
                            self.record_outcome(&request.url, FetchTier::Http, true, ms)
                                .await;
                        }
                        return Some(HedgeResult::Finished(Box::new(Ok(response))));
                    }
                    TierOutcome::DefinitiveNon2xx(response) => {
                        drop(browser_fut);
                        drop(permit);
                        return Some(HedgeResult::Finished(Box::new(Ok(response))));
                    }
                    TierOutcome::Fatal { mut error, ms } => {
                        drop(browser_fut);
                        drop(permit);
                        push_attempt(
                            attempts,
                            tier_attempts,
                            FetchTier::Http,
                            ms,
                            error.kind.as_str(),
                            error.deadline.as_deref(),
                        );
                        error.attempts = attempts.clone();
                        return Some(HedgeResult::Finished(Box::new(Err(error))));
                    }
                    TierOutcome::ThinBrowser { response, ms, .. } => {
                        drop(browser_fut);
                        drop(permit);
                        self.record_outcome(&request.url, FetchTier::Http, true, ms)
                            .await;
                        return Some(HedgeResult::Finished(Box::new(Ok(response))));
                    }
                    TierOutcome::ThinHttp {
                        visible,
                        response,
                        ms,
                    } => {
                        push_attempt(attempts, tier_attempts, FetchTier::Http, ms, "thin", None);
                        *best_thin = Some((visible, response, FetchTier::Http, ms));
                    }
                    TierOutcome::Escalatable { error, ms } => {
                        push_attempt(
                            attempts,
                            tier_attempts,
                            FetchTier::Http,
                            ms,
                            error.kind.as_str(),
                            error.deadline.as_deref(),
                        );
                        self.record_outcome(&request.url, FetchTier::Http, false, ms)
                            .await;
                        note_failure(first_error, later_errors, FetchTier::Http, error);
                    }
                }

                let (browser_res, browser_waf, browser_ms) = browser_fut.await;
                drop(permit);
                if let Some(vendor) = browser_waf {
                    *waf_vendor = Some(vendor);
                }
                let browser_outcome =
                    self.classify_attempt(request, FetchTier::Browser, browser_ms, browser_res);
                Some(
                    self.finish_browser_outcome(
                        request,
                        browser_outcome,
                        first_error,
                        later_errors,
                        attempts,
                        tier_attempts,
                        best_thin,
                    )
                    .await,
                )
            }
            FirstDone::Browser(browser_res, browser_waf, browser_ms) => {
                if let Some(vendor) = browser_waf {
                    *waf_vendor = Some(vendor);
                }
                let browser_outcome =
                    self.classify_attempt(request, FetchTier::Browser, browser_ms, browser_res);
                if let TierOutcome::Done {
                    response,
                    is_2xx: true,
                    ms,
                } = browser_outcome
                {
                    drop(http_fut);
                    drop(permit);
                    self.record_outcome(&request.url, FetchTier::Browser, true, ms)
                        .await;
                    return Some(HedgeResult::Finished(Box::new(Ok(response))));
                }

                let (http_res, http_waf, http_ms) = http_fut.await;
                drop(permit);
                if let Some(vendor) = http_waf {
                    *waf_vendor = Some(vendor);
                }
                let http_outcome =
                    self.classify_attempt(request, FetchTier::Http, http_ms, http_res);
                match http_outcome {
                    TierOutcome::Done {
                        response,
                        is_2xx,
                        ms,
                    } => {
                        if is_2xx {
                            self.record_outcome(&request.url, FetchTier::Http, true, ms)
                                .await;
                        }
                        return Some(HedgeResult::Finished(Box::new(Ok(response))));
                    }
                    TierOutcome::DefinitiveNon2xx(response) => {
                        return Some(HedgeResult::Finished(Box::new(Ok(response))));
                    }
                    TierOutcome::Fatal { mut error, ms } => {
                        push_attempt(
                            attempts,
                            tier_attempts,
                            FetchTier::Http,
                            ms,
                            error.kind.as_str(),
                            error.deadline.as_deref(),
                        );
                        error.attempts = attempts.clone();
                        return Some(HedgeResult::Finished(Box::new(Err(error))));
                    }
                    TierOutcome::ThinBrowser { response, ms, .. } => {
                        self.record_outcome(&request.url, FetchTier::Http, true, ms)
                            .await;
                        return Some(HedgeResult::Finished(Box::new(Ok(response))));
                    }
                    TierOutcome::ThinHttp {
                        visible,
                        response,
                        ms,
                    } => {
                        push_attempt(attempts, tier_attempts, FetchTier::Http, ms, "thin", None);
                        *best_thin = Some((visible, response, FetchTier::Http, ms));
                    }
                    TierOutcome::Escalatable { error, ms } => {
                        push_attempt(
                            attempts,
                            tier_attempts,
                            FetchTier::Http,
                            ms,
                            error.kind.as_str(),
                            error.deadline.as_deref(),
                        );
                        self.record_outcome(&request.url, FetchTier::Http, false, ms)
                            .await;
                        note_failure(first_error, later_errors, FetchTier::Http, error);
                    }
                }
                if http_waf.is_some() && initial_browser_waf.is_none() {
                    return Some(HedgeResult::Continue(
                        &[FetchTier::Browser, FetchTier::Headed][..],
                    ));
                }
                Some(
                    self.finish_browser_outcome(
                        request,
                        browser_outcome,
                        first_error,
                        later_errors,
                        attempts,
                        tier_attempts,
                        best_thin,
                    )
                    .await,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_browser_outcome(
        &self,
        request: &HttpRequest,
        outcome: TierOutcome,
        first_error: &mut Option<FetchError>,
        later_errors: &mut Vec<String>,
        attempts: &mut Vec<TierAttempt>,
        tier_attempts: &mut Vec<TierAttemptTrace>,
        best_thin: &mut Option<(usize, FetchResponse, FetchTier, u64)>,
    ) -> HedgeResult {
        match outcome {
            TierOutcome::Done {
                response,
                is_2xx,
                ms,
            } => {
                if let Some((_, _, FetchTier::Http, thin_ms)) = best_thin.take() {
                    self.record_outcome(&request.url, FetchTier::Http, false, thin_ms)
                        .await;
                }
                if is_2xx {
                    self.record_outcome(&request.url, FetchTier::Browser, true, ms)
                        .await;
                }
                HedgeResult::Finished(Box::new(Ok(response)))
            }
            TierOutcome::DefinitiveNon2xx(response) => {
                HedgeResult::Finished(Box::new(Ok(best_thin
                    .take()
                    .map_or(response, |(_, thin, ..)| thin))))
            }
            TierOutcome::ThinBrowser {
                visible,
                response,
                ms,
            }
            | TierOutcome::ThinHttp {
                visible,
                response,
                ms,
            } => {
                if let Some((seen, earlier, tier, earlier_ms)) = best_thin.take() {
                    if seen > visible {
                        self.record_outcome(&request.url, tier, true, earlier_ms)
                            .await;
                        return HedgeResult::Finished(Box::new(Ok(earlier)));
                    }
                    if tier == FetchTier::Http {
                        self.record_outcome(&request.url, FetchTier::Http, false, earlier_ms)
                            .await;
                    }
                }
                self.record_outcome(&request.url, FetchTier::Browser, true, ms)
                    .await;
                HedgeResult::Finished(Box::new(Ok(response)))
            }
            TierOutcome::Fatal { mut error, ms } => {
                push_attempt(
                    attempts,
                    tier_attempts,
                    FetchTier::Browser,
                    ms,
                    error.kind.as_str(),
                    error.deadline.as_deref(),
                );
                if error.kind == FetchErrorKind::ThinContent {
                    self.record_outcome(&request.url, FetchTier::Browser, false, ms)
                        .await;
                    error.attempts = attempts.clone();
                    return HedgeResult::Finished(Box::new(Err(error)));
                }
                error.attempts = attempts.clone();
                HedgeResult::Finished(Box::new(
                    best_thin
                        .take()
                        .map(|(_, mut thin, ..)| {
                            thin.degraded = Some(crate::DegradedInfo {
                                reason: crate::degraded_reason_for(&error),
                                tier_tried: "browser".into(),
                            });
                            thin.tier_attempts = tier_attempts.clone();
                            thin
                        })
                        .ok_or(error),
                ))
            }
            TierOutcome::Escalatable { error, ms } => {
                push_attempt(
                    attempts,
                    tier_attempts,
                    FetchTier::Browser,
                    ms,
                    error.kind.as_str(),
                    error.deadline.as_deref(),
                );
                self.record_outcome(&request.url, FetchTier::Browser, false, ms)
                    .await;
                note_failure(first_error, later_errors, FetchTier::Browser, error);
                HedgeResult::Continue(&[FetchTier::Headed][..])
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_max_speculative_hedges_defaults_on_missing_or_empty() {
        assert_eq!(
            parse_max_speculative_hedges(None),
            DEFAULT_MAX_SPECULATIVE_HEDGES
        );
        assert_eq!(
            parse_max_speculative_hedges(Some("")),
            DEFAULT_MAX_SPECULATIVE_HEDGES
        );
        assert_eq!(
            parse_max_speculative_hedges(Some("   \t\n ")),
            DEFAULT_MAX_SPECULATIVE_HEDGES
        );
    }

    #[test]
    fn parse_max_speculative_hedges_disables_on_zero_and_falsy_words() {
        for raw in [
            "0", " 0 ", "false", "FALSE", "False", "off", "OFF", "no", "NO", "\toff\n",
        ] {
            assert_eq!(parse_max_speculative_hedges(Some(raw)), 0, "raw={raw:?}");
        }
    }

    #[test]
    fn parse_max_speculative_hedges_clamps_valid_values() {
        assert_eq!(parse_max_speculative_hedges(Some("1")), 1);
        assert_eq!(parse_max_speculative_hedges(Some("2")), 2);
        assert_eq!(parse_max_speculative_hedges(Some(" 8 ")), 8);
        assert_eq!(
            parse_max_speculative_hedges(Some("16")),
            MAX_SPECULATIVE_HEDGES_CAP
        );
        assert_eq!(
            parse_max_speculative_hedges(Some("17")),
            MAX_SPECULATIVE_HEDGES_CAP
        );
        assert_eq!(
            parse_max_speculative_hedges(Some("9999")),
            MAX_SPECULATIVE_HEDGES_CAP
        );
    }

    #[test]
    fn parse_max_speculative_hedges_falls_back_on_invalid_strings() {
        for raw in ["abc", "-1", "1.5", "true", "on", "yes", "2x"] {
            assert_eq!(
                parse_max_speculative_hedges(Some(raw)),
                DEFAULT_MAX_SPECULATIVE_HEDGES,
                "raw={raw:?}"
            );
        }
    }
}
