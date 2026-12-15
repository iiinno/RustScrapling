//! Tier selection (`fetch` / `fetch_from`), auto-escalation ladder, challenge
//! hooks, clearance replay, and per-tier attempt execution on [`Fetcher`],
//! split out of `lib.rs` (#187).

use crate::escalate::*;
use crate::learning::{BanditArm, BlockKind};
use crate::*;

impl Fetcher {
    pub async fn fetch(
        &self,
        mut request: HttpRequest,
        tier: FetchTier,
    ) -> Result<FetchResponse, FetchError> {
        let host = domain(&request.url)?;
        if let Some(auth_runtime) = self.auth.clone() {
            if let Some(grant) = auth_runtime.store().grant_for_url(&request.url)? {
                let allow_escalation = tier != FetchTier::Http;
                return self
                    .fetch_authenticated(request, tier, allow_escalation, auth_runtime, grant)
                    .await;
            }
        }
        let fingerprint = self.effective_fingerprint();
        fingerprint.apply_to_http_request(&mut request);
        if let Some(router) = &self.mirror_router {
            let budget = self.overall_budget();
            if let Ok(Some(mut resp)) = tokio::time::timeout(
                budget,
                router.try_fetch(&self.http, &self.rate_limiter, &request),
            )
            .await
            {
                if resp.fingerprint.is_none() {
                    resp.fingerprint = Some(fingerprint.metadata());
                }
                return Ok(resp);
            }
        }
        // Rung 0: Distilled API promotion (#287). Replays a previously distilled
        // backing JSON API over pure HTTP/2 before touching Rung 1/2, falling
        // back to the normal ladder on auth failure, schema drift, or empty data.
        if let Some(mut resp) = self.try_distilled_rung0(&request).await {
            if resp.fingerprint.is_none() {
                resp.fingerprint = Some(fingerprint.metadata());
            }
            return Ok(resp);
        }
        // HAR-to-API Adapter layer (#309). Executes a learned declarative site
        // adapter above HTTP/browser tiers, recording outcomes in learning stats
        // and falling back automatically on schema drift, auth error, or failure.
        if let Some(mut resp) = self.try_har_adapter(&request).await {
            if resp.fingerprint.is_none() {
                resp.fingerprint = Some(fingerprint.metadata());
            }
            return Ok(resp);
        }
        let playbook_tier = self.apply_limitbreak_playbook(&host, &mut request);
        // Learned-first alternate shortcut: when a host has a proven alternate,
        // try it directly before spending time on the primary URL (Issue #132).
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

        let primary_outcome = if tier != FetchTier::Auto {
            let budget = self.overall_budget();
            let deadline = tokio::time::Instant::now() + budget;
            let outcome = match tokio::time::timeout_at(deadline, async {
                if tier == FetchTier::Http {
                    self.attempt_http_with_warmup(&request, &mut None).await
                } else {
                    self.attempt_within(&request, tier, &mut None, Some(deadline))
                        .await
                }
            })
            .await
            {
                Ok(result) => result,
                Err(_) => Err(overall_timeout_error(budget)),
            };
            if deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .is_zero()
            {
                outcome
            } else {
                match tokio::time::timeout_at(
                    deadline,
                    self.maybe_fallback_alternates(
                        &request,
                        &host,
                        outcome.clone(),
                        tried_alternate.as_deref(),
                    ),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => outcome,
                }
            }
        } else {
            let start = match playbook_tier {
                Some(preferred) if preferred != FetchTier::Auto => preferred,
                _ if self.options.trust_warmup => FetchTier::Http,
                _ => self
                    .learned_tier(&request.url)
                    .await
                    .unwrap_or(FetchTier::Http),
            };
            self.fetch_auto_internal(request.clone(), start, false, tried_alternate.as_deref())
                .await
        };
        let mut response = self
            .maybe_archive_fallback(&request, primary_outcome)
            .await?;
        if response.fingerprint.is_none() {
            response.fingerprint = Some(fingerprint.metadata());
        }
        Ok(response)
    }

    /// The automatic ladder from `start` rather than from the tier this
    /// fetcher learned, for a caller that keeps its own routes (the daemon).
    /// `start` is where the ladder begins, not the only tier it may use.
    pub async fn fetch_from(
        &self,
        mut request: HttpRequest,
        start: FetchTier,
    ) -> Result<FetchResponse, FetchError> {
        let host = domain(&request.url)?;
        if start == FetchTier::Auto {
            return self.fetch(request, FetchTier::Auto).await;
        }
        if let Some(auth_runtime) = self.auth.clone() {
            if let Some(grant) = auth_runtime.store().grant_for_url(&request.url)? {
                return self
                    .fetch_authenticated(request, start, true, auth_runtime, grant)
                    .await;
            }
        }
        let fingerprint = self.effective_fingerprint();
        fingerprint.apply_to_http_request(&mut request);
        if let Some(router) = &self.mirror_router {
            let budget = self.overall_budget();
            if let Ok(Some(mut resp)) = tokio::time::timeout(
                budget,
                router.try_fetch(&self.http, &self.rate_limiter, &request),
            )
            .await
            {
                if resp.fingerprint.is_none() {
                    resp.fingerprint = Some(fingerprint.metadata());
                }
                return Ok(resp);
            }
        }
        if let Some(mut resp) = self.try_distilled_rung0(&request).await {
            if resp.fingerprint.is_none() {
                resp.fingerprint = Some(fingerprint.metadata());
            }
            return Ok(resp);
        }
        if let Some(mut resp) = self.try_har_adapter(&request).await {
            if resp.fingerprint.is_none() {
                resp.fingerprint = Some(fingerprint.metadata());
            }
            return Ok(resp);
        }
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
        let primary_outcome = self
            .fetch_auto_internal(request.clone(), start, false, tried_alternate.as_deref())
            .await;
        let mut response = self
            .maybe_archive_fallback(&request, primary_outcome)
            .await?;
        if response.fingerprint.is_none() {
            response.fingerprint = Some(fingerprint.metadata());
        }
        Ok(response)
    }

    pub(crate) async fn maybe_archive_fallback(
        &self,
        request: &HttpRequest,
        outcome: Result<FetchResponse, FetchError>,
    ) -> Result<FetchResponse, FetchError> {
        if !self.options.archive_fallback || request.method != "GET" || request.body.is_some() {
            return outcome;
        }
        let trigger = match &outcome {
            Ok(resp) => crate::archive::trigger_for_status(resp.status),
            Err(err) => crate::archive::trigger_for_error(err),
        };
        let Some(trigger) = trigger else {
            return outcome;
        };
        let cdx_url = crate::archive::wayback_cdx_url();
        let web_base = crate::archive::wayback_web_base();
        let budget = self.overall_budget();
        let archived = tokio::time::timeout(
            budget,
            crate::archive::fetch_wayback_snapshot(
                &self.http,
                &request.url,
                trigger,
                &cdx_url,
                &web_base,
            ),
        )
        .await
        .ok()
        .flatten();
        match archived {
            Some(resp) => Ok(resp),
            None => outcome,
        }
    }

    pub(crate) fn try_hydrate_ssr_response(response: &mut FetchResponse) -> bool {
        if !crate::ssr::has_ssr_markers(&response.body) {
            return false;
        }
        let Ok(source) = ContentInput::from(&*response).decode_source_cow() else {
            return false;
        };
        let primary_meta = if crate::ssr::has_academic_citation_markers(source.as_bytes()) {
            let meta = crate::ssr::extract_primary_source_meta(&source, &response.final_url);
            meta.has_academic_citation().then_some(meta)
        } else {
            None
        };
        let Some(hydrated) = crate::ssr::extract_ssr_hydration(&source, &response.final_url) else {
            return false;
        };
        response.body = hydrated.html.into_bytes();
        response
            .headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
        response.headers.push((
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        ));
        response.source = Some(ResponseSource::ssr_hydration(
            response.final_url.clone(),
            hydrated.kind.as_str(),
        ));
        response
            .captured_json
            .push(rustscrapling_extract::CapturedJson {
                url: format!("{}#ssr:{}", response.final_url, hydrated.kind.as_str()),
                body: hydrated.raw_json,
            });
        if let Some(meta) = primary_meta {
            if let Ok(body) = serde_json::to_string(&meta) {
                response
                    .captured_json
                    .push(rustscrapling_extract::CapturedJson {
                        url: format!("{}#primary_source_meta", response.final_url),
                        body,
                    });
            }
        }
        true
    }

    pub(crate) fn maybe_attach_primary_source_meta(response: &mut FetchResponse) {
        if !(200..300).contains(&response.status)
            || content::is_non_html_api_or_markdown(&response.headers)
            || !crate::ssr::has_academic_citation_markers(&response.body)
        {
            return;
        }
        let tag_url = format!("{}#primary_source_meta", response.final_url);
        if response.captured_json.iter().any(|c| c.url == tag_url) {
            return;
        }
        let Ok(source) = ContentInput::from(&*response).decode_source_cow() else {
            return;
        };
        let meta = crate::ssr::extract_primary_source_meta(&source, &response.final_url);
        if meta.has_academic_citation() {
            if let Ok(body) = serde_json::to_string(&meta) {
                response
                    .captured_json
                    .push(rustscrapling_extract::CapturedJson { url: tag_url, body });
            }
        }
    }

    pub(crate) fn mark_direct_markdown_source(response: &mut FetchResponse) {
        if response.source.is_some() {
            return;
        }
        let kind = if rustscrapling_http::has_markdown_content_type(&response.headers) {
            "text_markdown"
        } else if let Some(src) = rustscrapling_http::llms_txt_source_for_url(&response.final_url) {
            src.as_str()
        } else {
            "text_plain_markdown"
        };
        response.source = Some(ResponseSource {
            url: response.final_url.clone(),
            via: "markdown_negotiation".to_owned(),
            alternate_id: Some(kind.to_owned()),
        });
    }

    pub(crate) async fn try_challenge_hook(
        &self,
        req: &HttpRequest,
        tier: FetchTier,
        response: &FetchResponse,
    ) -> Result<Option<FetchResponse>, FetchError> {
        let Some(lb) = &self.limitbreak else {
            return Ok(None);
        };
        if lb.challenge_hook().is_none() {
            return Ok(None);
        }
        // The hook is an external process: run it off the async workers so a
        // slow solver does not stall other fetches on this runtime.
        let runtime = Arc::clone(lb);
        let url = req.url.clone();
        let status = response.status;
        let resolution = tokio::task::spawn_blocking(move || {
            runtime.invoke_challenge_hook(&url, Some(status), tier)
        })
        .await
        .map_err(|err| {
            FetchError::new(
                FetchErrorKind::Plugin,
                format!("challenge hook task failed: {err}"),
                "Check the LimitBreak challenge_hook plugin",
            )
        })?
        .map_err(FetchError::from)?;
        let Some(resolution) = resolution else {
            return Ok(None);
        };
        if !resolution.headers.is_empty() {
            let mut replayed = req.clone();
            for (name, value) in resolution.headers {
                replayed
                    .headers
                    .retain(|existing, _| !existing.eq_ignore_ascii_case(&name));
                replayed.headers.insert(name, value);
            }
            let next = self.http_request(&replayed).await?;
            return Ok(Some(next));
        }
        if let Some(html) = resolution.html {
            return Ok(Some(
                FetchResponse::new(
                    200,
                    response.final_url.clone(),
                    vec![("content-type".into(), "text/html; charset=utf-8".into())],
                    html.into_bytes(),
                    tier,
                )
                .with_protocol(format!("challenge_hook:{}", resolution.plugin_id))
                .with_attempt_metadata(response.attempt_metadata),
            ));
        }
        Ok(None)
    }

    pub(crate) async fn fetch_auto_internal(
        &self,
        request: HttpRequest,
        mut initial: FetchTier,
        force_hedge: bool,
        skip_alternate_id: Option<&str>,
    ) -> Result<FetchResponse, FetchError> {
        // A host learned on the headed tier starts with Cloudflare WAF routing
        // (D-044, D-061); without this a ladder starting at Headed would skip it.
        let mut waf_vendor = (initial == FetchTier::Headed).then_some(WafVendor::Cloudflare);
        // A host whose challenge a browser already cleared is read over HTTP
        // with that clearance first (D-049, #130). When that is not the page,
        // the plain HTTP tier would only be challenged: the ladder starts at
        // the browser.
        match self.replay_clearance(&request).await {
            Some(Replay::Page(response)) => return Ok(*response),
            Some(Replay::NeedsBrowser { cloudflare: is_cf }) => {
                if is_cf {
                    waf_vendor = Some(WafVendor::Cloudflare);
                }
                if initial == FetchTier::Http {
                    initial = FetchTier::Browser;
                }
            }
            None => {}
        }
        let mut candidates = match initial {
            FetchTier::Http => &[FetchTier::Http, FetchTier::Browser, FetchTier::Headed][..],
            FetchTier::Browser => &[FetchTier::Browser, FetchTier::Headed][..],
            FetchTier::Headed => &[FetchTier::Headed][..],
            FetchTier::Auto => unreachable!(),
        };
        let overall_budget = self.overall_budget();
        let overall_deadline = tokio::time::Instant::now() + overall_budget;
        let mut first_error = None;
        let mut later_errors: Vec<String> = Vec::new();
        let mut attempts: Vec<TierAttempt> = Vec::new();
        let mut tier_attempts: Vec<TierAttemptTrace> = Vec::new();
        let mut last_url: Option<String> = Some(request.url.clone());
        let mut best_thin: Option<(usize, FetchResponse, FetchTier, u64)> = None;
        let mut last_html: Option<String> = None;
        let mut degraded_reason: Option<(String, FetchTier)> = None;
        let mut tried_pre_browser_alternates = false;
        if initial == FetchTier::Http && !self.options.trust_warmup {
            if let Some(outcome) = self
                .try_hedged_http_browser(
                    &request,
                    &mut waf_vendor,
                    &mut first_error,
                    &mut later_errors,
                    &mut attempts,
                    &mut tier_attempts,
                    &mut best_thin,
                    force_hedge,
                    overall_budget,
                    overall_deadline,
                )
                .await
            {
                match outcome {
                    hedge::HedgeResult::Finished(result) => return *result,
                    hedge::HedgeResult::Continue(next) => candidates = next,
                }
            }
        }
        // `waf_vendor` is set when a tier (or clearance replay) answered with a
        // recognized WAF challenge/block: the browser tier then goes straight
        // to Chrome with the vendor's strategy (D-041, D-061).
        for &choice in candidates {
            if choice != FetchTier::Http && self.browser.is_none() {
                break;
            }
            // A headed window is Chrome's last try at a WAF challenge whose
            // vendor strategy allows headed escalation (D-044, D-061). Any
            // other failure, or a thin page already in hand, is not worth
            // opening a window for.
            if choice == FetchTier::Headed
                && (!waf_vendor.is_some_and(|v| v.strategy().allow_headed) || best_thin.is_some())
            {
                break;
            }
            let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let err = overall_timeout_error(overall_budget);
                if let Some((_, mut response, tier, ms)) = best_thin {
                    self.record_outcome(&request.url, tier, true, ms).await;
                    response.tier_attempts = tier_attempts;
                    return Ok(response);
                }
                return Err(err);
            }
            let started = Instant::now();
            let tier_result = if choice == FetchTier::Http {
                let http_budget = effective_auto_http_tier_budget(
                    overall_budget,
                    self.browser.is_some(),
                    self.options.http_tier_timeout,
                )
                .min(remaining);
                let tier_deadline = tokio::time::Instant::now() + http_budget;
                match tokio::time::timeout_at(
                    tier_deadline,
                    self.attempt_http_with_warmup(&request, &mut waf_vendor),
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
                }
            } else {
                match tokio::time::timeout_at(
                    overall_deadline,
                    self.attempt_within(&request, choice, &mut waf_vendor, Some(overall_deadline)),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(overall_timeout_error(overall_budget)),
                }
            };
            match tier_result {
                Ok(mut response) => {
                    // HEAD carries no body by definition, so a 2xx answer is
                    // usable without a content check.
                    if request.method == "HEAD" {
                        let ms = started.elapsed().as_millis() as u64;
                        let outcome = if response
                            .source
                            .as_ref()
                            .is_some_and(|s| s.via == "ssr_hydration")
                        {
                            "ssr_hydrated"
                        } else {
                            "ok"
                        };
                        tier_attempts.push(TierAttemptTrace {
                            tier: choice,
                            outcome: outcome.into(),
                            deadline: None,
                            elapsed_ms: ms,
                        });
                        if (200..300).contains(&response.status) {
                            Self::maybe_attach_primary_source_meta(&mut response);
                            self.record_outcome(&request.url, choice, true, ms).await;
                        }
                        response.tier_attempts = tier_attempts;
                        return Ok(response);
                    }
                    let Some(error) = content_defect(
                        response.status,
                        &response.headers,
                        &response.body,
                        response.tier,
                        &response.final_url,
                    ) else {
                        let ms = started.elapsed().as_millis() as u64;
                        let is_2xx = (200..300).contains(&response.status);
                        // Direct Markdown pass-through: `text/markdown`,
                        // `text/x-markdown`, and `text/plain` Markdown-for-Agents
                        // endpoints (`/llms.txt`, `.md`, Mintlify/Cloudflare)
                        // resolve directly on Tier 1 HTTP without HTML stripping
                        // or browser escalation.
                        if is_2xx
                            && choice == FetchTier::Http
                            && content::is_direct_markdown_response(
                                response.status,
                                &response.headers,
                                &response.body,
                                &response.final_url,
                            )
                        {
                            Self::mark_direct_markdown_source(&mut response);
                            tier_attempts.push(TierAttemptTrace {
                                tier: choice,
                                outcome: "markdown_direct".into(),
                                deadline: None,
                                elapsed_ms: ms,
                            });
                            self.record_outcome(&request.url, choice, true, ms).await;
                            response.tier_attempts = tier_attempts;
                            return Ok(response);
                        }
                        let metrics = if is_2xx && self.options.detect_blocks {
                            content_metrics(&response.headers, &response.body, &response.final_url)
                        } else {
                            None
                        };
                        let thin = metrics.is_some_and(|(visible, threshold)| visible < threshold);
                        // Tier 1.5 SSR hydration fast-path: when an HTTP 2xx HTML
                        // response looks like a thin JS shell, check embedded SSR
                        // hydration payloads (`__NEXT_DATA__`, `__NUXT__`,
                        // `window.__INITIAL_STATE__`, rich JSON-LD) before
                        // launching a browser.
                        if thin
                            && choice == FetchTier::Http
                            && is_2xx
                            && Self::try_hydrate_ssr_response(&mut response)
                        {
                            tier_attempts.push(TierAttemptTrace {
                                tier: choice,
                                outcome: "ssr_hydrated".into(),
                                deadline: None,
                                elapsed_ms: ms,
                            });
                            self.record_outcome(&request.url, choice, true, ms).await;
                            response.tier_attempts = tier_attempts;
                            return Ok(response);
                        }
                        // Only a thin HTTP page that runs scripts is rendered: a
                        // short static page is what the page is, a thin browser
                        // page too, and no headed window is opened for either.
                        if thin
                            && choice == FetchTier::Http
                            && self.browser.is_some()
                            && content::has_executable_script(&String::from_utf8_lossy(
                                &response.body,
                            ))
                        {
                            tier_attempts.push(TierAttemptTrace {
                                tier: choice,
                                outcome: "thin".into(),
                                deadline: None,
                                elapsed_ms: ms,
                            });
                            let visible = metrics.map_or(0, |(v, _)| v);
                            if !tried_pre_browser_alternates {
                                tried_pre_browser_alternates = true;
                                if let Ok(host) = domain(&request.url) {
                                    let html_hint =
                                        String::from_utf8_lossy(&response.body).into_owned();
                                    if let Ok(Some(mut alt)) = tokio::time::timeout_at(
                                        overall_deadline,
                                        self.try_playbook_alternates(
                                            &request,
                                            &host,
                                            None,
                                            true,
                                            Some(&html_hint),
                                            skip_alternate_id,
                                        ),
                                    )
                                    .await
                                    {
                                        alt.tier_attempts = tier_attempts;
                                        return Ok(alt);
                                    }
                                }
                            }
                            if best_thin.as_ref().is_none_or(|(seen, ..)| visible > *seen) {
                                best_thin = Some((visible, response, choice, ms));
                            }
                            continue;
                        }
                        if thin {
                            let visible = metrics.map_or(0, |(v, _)| v);
                            if let Some((seen, mut earlier, tier, earlier_ms)) = best_thin.take() {
                                if seen > visible {
                                    tier_attempts.push(TierAttemptTrace {
                                        tier: choice,
                                        outcome: "thin".into(),
                                        deadline: None,
                                        elapsed_ms: ms,
                                    });
                                    self.record_outcome(&request.url, tier, true, earlier_ms)
                                        .await;
                                    earlier.tier_attempts = tier_attempts;
                                    return Ok(earlier);
                                }
                            }
                        }
                        if choice != FetchTier::Http {
                            if let Some((_, _, FetchTier::Http, thin_ms)) = best_thin.take() {
                                self.record_outcome(&request.url, FetchTier::Http, false, thin_ms)
                                    .await;
                            }
                        }
                        let outcome = if response
                            .source
                            .as_ref()
                            .is_some_and(|s| s.via == "ssr_hydration")
                        {
                            "ssr_hydrated"
                        } else {
                            "ok"
                        };
                        tier_attempts.push(TierAttemptTrace {
                            tier: choice,
                            outcome: outcome.into(),
                            deadline: None,
                            elapsed_ms: ms,
                        });
                        if (200..300).contains(&response.status) {
                            Self::maybe_attach_primary_source_meta(&mut response);
                            self.record_outcome(&request.url, choice, true, ms).await;
                        }
                        response.tier_attempts = tier_attempts;
                        return Ok(response);
                    };
                    // Tier 1.5 SSR hydration fast-path for empty JS shells
                    // (`NeedsRendering`, e.g., `<div id="__next"></div>` with
                    // embedded `__NEXT_DATA__` / `__NUXT__` / `__INITIAL_STATE__`
                    // / rich JSON-LD).
                    if choice == FetchTier::Http
                        && (200..300).contains(&response.status)
                        && error.kind == FetchErrorKind::NeedsRendering
                        && Self::try_hydrate_ssr_response(&mut response)
                    {
                        let ms = started.elapsed().as_millis() as u64;
                        tier_attempts.push(TierAttemptTrace {
                            tier: choice,
                            outcome: "ssr_hydrated".into(),
                            deadline: None,
                            elapsed_ms: ms,
                        });
                        self.record_outcome(&request.url, choice, true, ms).await;
                        response.tier_attempts = tier_attempts;
                        return Ok(response);
                    }
                    if !response.body.is_empty() {
                        let candidate = String::from_utf8_lossy(&response.body).into_owned();
                        if last_html.is_none()
                            || playbook::discover_amphtml_url(&candidate, &request.url).is_some()
                        {
                            last_html = Some(candidate);
                        }
                    }
                    // A definitive non-2xx answer is not a success, but it is
                    // still the answer: callers (robots.txt, a 404 page) need
                    // the status rather than a transport error.
                    if !(200..300).contains(&response.status)
                        && error.kind != FetchErrorKind::Blocked
                    {
                        let mut chosen = best_thin.map_or(response, |(_, thin, ..)| thin);
                        chosen.tier_attempts = tier_attempts;
                        return Ok(chosen);
                    }
                    // A refusal stays a failure, but the next tier may still
                    // serve the page. `detect_blocks=false` keeps the old
                    // "return the refusal without escalating" contract.
                    if error.kind == FetchErrorKind::Blocked && !self.options.detect_blocks {
                        response.tier_attempts = tier_attempts;
                        return Ok(response);
                    }
                    last_url = Some(response.final_url.clone());
                    let ms = started.elapsed().as_millis() as u64;
                    attempts.push(TierAttempt {
                        tier: tier_name(choice).into(),
                        ms,
                        kind: error.kind.as_str().into(),
                    });
                    if !escalatable(&error, self.options.detect_blocks) {
                        let mut error = error;
                        if error.final_url.is_none() {
                            error.final_url = last_url;
                        }
                        error.attempts = attempts;
                        return best_thin
                            .map(|(_, mut thin, ..)| {
                                if matches!(choice, FetchTier::Browser | FetchTier::Headed) {
                                    thin.degraded = Some(DegradedInfo {
                                        reason: degraded_reason_for(&error),
                                        tier_tried: tier_name(choice).into(),
                                    });
                                }
                                thin.tier_attempts = tier_attempts;
                                thin
                            })
                            .ok_or(error);
                    }
                    tier_attempts.push(TierAttemptTrace {
                        tier: choice,
                        outcome: error.kind.as_str().into(),
                        deadline: error.deadline.clone(),
                        elapsed_ms: ms,
                    });
                    if best_thin.is_some()
                        && matches!(choice, FetchTier::Browser | FetchTier::Headed)
                    {
                        degraded_reason = Some((degraded_reason_for(&error), choice));
                    }
                    self.record_outcome(&request.url, choice, false, ms).await;
                    note_failure(&mut first_error, &mut later_errors, choice, error);
                    // Pre-browser playbook alternate fast-path (#85): when HTTP
                    // fails on a host with a matching playbook alternate (e.g.
                    // Reddit `.json` / `.rss` / `old.reddit.com`), try the
                    // lightweight HTTP alternate before escalating to the heavy
                    // browser tier (Obscura/Chrome).
                    if choice == FetchTier::Http
                        && self.browser.is_some()
                        && !tried_pre_browser_alternates
                    {
                        tried_pre_browser_alternates = true;
                        if let Ok(host) = domain(&request.url) {
                            if let Ok(Some(mut alt)) = tokio::time::timeout_at(
                                overall_deadline,
                                self.try_playbook_alternates(
                                    &request,
                                    &host,
                                    first_error.as_ref(),
                                    false,
                                    last_html.as_deref(),
                                    skip_alternate_id,
                                ),
                            )
                            .await
                            {
                                alt.tier_attempts = tier_attempts;
                                return Ok(alt);
                            }
                        }
                    }
                }
                Err(err) => {
                    if let Some(url) = &err.final_url {
                        last_url = Some(url.clone());
                    }
                    let ms = started.elapsed().as_millis() as u64;
                    attempts.push(TierAttempt {
                        tier: tier_name(choice).into(),
                        ms,
                        kind: err.kind.as_str().into(),
                    });
                    tier_attempts.push(TierAttemptTrace {
                        tier: choice,
                        outcome: err.kind.as_str().into(),
                        deadline: err.deadline.clone(),
                        elapsed_ms: ms,
                    });
                    if err.kind == FetchErrorKind::ThinContent {
                        self.record_outcome(&request.url, choice, false, ms).await;
                        let mut err = err;
                        if err.final_url.is_none() {
                            err.final_url = last_url;
                        }
                        err.attempts = attempts;
                        return Err(err);
                    }
                    if !escalatable(&err, self.options.detect_blocks) {
                        if let Ok(host) = domain(&request.url) {
                            if let Some(alt) = self
                                .try_playbook_alternates(
                                    &request,
                                    &host,
                                    Some(&err),
                                    false,
                                    last_html.as_deref(),
                                    skip_alternate_id,
                                )
                                .await
                            {
                                return Ok(alt);
                            }
                        }
                        let mut err = err;
                        if err.final_url.is_none() {
                            err.final_url = last_url;
                        }
                        err.attempts = attempts;
                        return best_thin
                            .map(|(_, mut thin, ..)| {
                                if matches!(choice, FetchTier::Browser | FetchTier::Headed) {
                                    thin.degraded = Some(DegradedInfo {
                                        reason: degraded_reason_for(&err),
                                        tier_tried: tier_name(choice).into(),
                                    });
                                }
                                thin.tier_attempts = tier_attempts;
                                thin
                            })
                            .ok_or(err);
                    }
                    if best_thin.is_some()
                        && matches!(choice, FetchTier::Browser | FetchTier::Headed)
                    {
                        degraded_reason = Some((degraded_reason_for(&err), choice));
                    }
                    self.record_outcome(&request.url, choice, false, ms).await;
                    note_failure(&mut first_error, &mut later_errors, choice, err);
                    if choice == FetchTier::Http
                        && self.browser.is_some()
                        && !tried_pre_browser_alternates
                    {
                        tried_pre_browser_alternates = true;
                        if let Ok(host) = domain(&request.url) {
                            if let Ok(Some(mut alt)) = tokio::time::timeout_at(
                                overall_deadline,
                                self.try_playbook_alternates(
                                    &request,
                                    &host,
                                    first_error.as_ref(),
                                    false,
                                    last_html.as_deref(),
                                    skip_alternate_id,
                                ),
                            )
                            .await
                            {
                                alt.tier_attempts = tier_attempts;
                                return Ok(alt);
                            }
                        }
                    }
                }
            }
        }
        if let Some((_, mut response, tier, ms)) = best_thin {
            // Try playbook alternates (including `<link rel="amphtml">`) when
            // primary produced only a thin page and alternates were not already
            // attempted before browser escalation.
            if !tried_pre_browser_alternates {
                if let Ok(host) = domain(&request.url) {
                    let html_hint = String::from_utf8_lossy(&response.body).into_owned();
                    if let Some(alt) = self
                        .try_playbook_alternates(
                            &request,
                            &host,
                            None,
                            true,
                            Some(&html_hint),
                            skip_alternate_id,
                        )
                        .await
                    {
                        return Ok(alt);
                    }
                }
            }
            // No later tier or alternate produced more; the thin page is still the answer.
            if let Some((reason, tried)) = degraded_reason {
                response.degraded = Some(DegradedInfo {
                    reason,
                    tier_tried: tier_name(tried).into(),
                });
            }
            self.record_outcome(&request.url, tier, true, ms).await;
            response.tier_attempts = tier_attempts;
            return Ok(response);
        }
        if let Some(error) = first_error.as_mut() {
            if !later_errors.is_empty() {
                error.message = format!("{}; then {}", error.message, later_errors.join("; "));
            }
            if error.final_url.is_none() {
                error.final_url = last_url.clone();
            }
            error.attempts = attempts.clone();
        }
        let primary_err = first_error.unwrap_or(
            FetchError::new(
                FetchErrorKind::BrowserUnavailable,
                "no acquisition backend available",
                NO_BROWSER_HINT,
            )
            .with_optional_final_url(last_url)
            .with_attempts(attempts),
        );
        if !tried_pre_browser_alternates {
            if let Ok(host) = domain(&request.url) {
                if let Some(alt) = self
                    .try_playbook_alternates(
                        &request,
                        &host,
                        Some(&primary_err),
                        false,
                        last_html.as_deref(),
                        skip_alternate_id,
                    )
                    .await
                {
                    return Ok(alt);
                }
            }
        }
        Err(primary_err)
    }
    /// The page over HTTP with a kept multi-WAF clearance, when one applies
    /// (`None` when none does). A challenge, a refusal (403/429/WAF block) or
    /// a transport error immediately evicts the clearance. A page the browser
    /// rendered more of keeps it: the clearance worked, the page needs the
    /// browser.
    pub(crate) async fn replay_clearance(&self, request: &HttpRequest) -> Option<Replay> {
        let egress = self.http.options().proxy.as_deref();
        let ip_family = self.learned_ip_family(&request.url).await;
        let (prepared, rendered_text, vendor) = self
            .clearances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prepare_for_egress_and_family(request, egress, ip_family)?;
        let client = match ip_family {
            Some(family) => self.http_client_for_ip_family(family).ok()?,
            None => self.http.clone(),
        };
        let (outcome, accepted) = match client.request(prepared).await {
            Ok(response) => {
                let response = FetchResponse::from(response);
                let waf_blocked =
                    waf::classify_waf(response.status, &response.headers, &response.body);
                let refused_status = matches!(response.status, 403 | 429);
                let defect = content_defect(
                    response.status,
                    &response.headers,
                    &response.body,
                    response.tier,
                    &response.final_url,
                );
                let two_xx = (200..300).contains(&response.status);
                if cloudflare_challenge(&response.headers, &response.body) {
                    (Replay::NeedsBrowser { cloudflare: true }, false)
                } else if refused_status || waf_blocked.is_some() {
                    let is_cf = waf_blocked == Some(WafVendor::Cloudflare)
                        || vendor == WafVendor::Cloudflare;
                    (Replay::NeedsBrowser { cloudflare: is_cf }, false)
                } else if let Some(defect) = defect {
                    if !two_xx && defect.kind != FetchErrorKind::Blocked {
                        // A definitive answer (a 404) is the answer, as on
                        // the ladder.
                        (Replay::Page(Box::new(response)), true)
                    } else {
                        let is_cf = defect.waf_vendor == Some(WafVendor::Cloudflare)
                            || vendor == WafVendor::Cloudflare;
                        (Replay::NeedsBrowser { cloudflare: is_cf }, two_xx)
                    }
                } else if thinner_than_rendered(&response.body, rendered_text) {
                    (
                        Replay::NeedsBrowser {
                            cloudflare: vendor == WafVendor::Cloudflare,
                        },
                        true,
                    )
                } else {
                    let mut response = response;
                    attach_warnings(&mut response);
                    (Replay::Page(Box::new(response)), true)
                }
            }
            Err(_) => (
                Replay::NeedsBrowser {
                    cloudflare: vendor == WafVendor::Cloudflare,
                },
                false,
            ),
        };
        let mut clearances = self
            .clearances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if accepted {
            clearances.confirm_for_egress_and_family(&request.url, egress, ip_family);
        } else {
            clearances.refuse_for_egress_and_family(&request.url, egress, ip_family);
        }
        Some(outcome)
    }

    pub(crate) async fn attempt(
        &self,
        req: &HttpRequest,
        tier: FetchTier,
        waf_vendor: &mut Option<WafVendor>,
    ) -> Result<FetchResponse, FetchError> {
        self.attempt_within(req, tier, waf_vendor, None).await
    }

    /// One tier's attempt. `waf_vendor` carries what earlier tiers saw: when
    /// set, the browser is asked through [`BrowserBackend::fetch_waf`]; when
    /// this tier's own answer matches a WAF vendor, it is set for the tiers
    /// after it.
    pub(crate) async fn attempt_within(
        &self,
        req: &HttpRequest,
        tier: FetchTier,
        waf_vendor: &mut Option<WafVendor>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<FetchResponse, FetchError> {
        let response: FetchResponse = match tier {
            FetchTier::Http => match deadline {
                Some(d) => {
                    self.http_request_following_client_redirects_until(req, d)
                        .await
                }
                None => self.http_request_following_client_redirects(req).await,
            },
            FetchTier::Browser | FetchTier::Headed => {
                if req.method != "GET" || req.body.is_some() {
                    return Err(FetchError::new(
                        FetchErrorKind::InvalidRequest,
                        "browser tier only supports GET requests",
                        "use HTTP for POST or PUT",
                    ));
                }
                let browser = self.browser.as_ref().ok_or_else(|| {
                    FetchError::new(
                        FetchErrorKind::BrowserUnavailable,
                        "browser backend not configured",
                        NO_BROWSER_HINT,
                    )
                })?;
                let headed = tier == FetchTier::Headed;
                let remaining =
                    deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                let effective_timeout = match (remaining, self.options.browser_timeout) {
                    (Some(r), Some(bt)) => Some(r.min(bt)),
                    (Some(r), None) => Some(r),
                    (None, Some(bt)) => Some(bt),
                    (None, None) => None,
                };
                let browser_fut = async {
                    match (effective_timeout, *waf_vendor) {
                        (Some(timeout), Some(vendor)) => {
                            browser
                                .fetch_waf_with_timeout(&req.url, headed, vendor, timeout)
                                .await
                        }
                        (Some(timeout), None) => {
                            browser.fetch_with_timeout(&req.url, headed, timeout).await
                        }
                        (None, Some(vendor)) => browser.fetch_waf(&req.url, headed, vendor).await,
                        (None, None) => browser.fetch(&req.url, headed).await,
                    }
                };
                let fetched = if let Some(budget) = self.options.browser_timeout {
                    tokio::time::timeout(budget, browser_fut)
                        .await
                        .map_err(|_| {
                            FetchError::new(
                                FetchErrorKind::Timeout,
                                format!("browser tier timed out after {}ms", budget.as_millis()),
                                "increase --timeout or retry later",
                            )
                            .with_deadline(DEADLINE_NAVIGATION.to_owned())
                        })?
                } else {
                    browser_fut.await
                };
                let mut result = fetched.map_err(|mut err| {
                    if err.kind == FetchErrorKind::Blocked && err.waf_vendor.is_none() {
                        err.waf_vendor = *waf_vendor;
                    }
                    err
                })?;
                result.tier = tier;
                Ok(result)
            }
            FetchTier::Auto => unreachable!(),
        }?;
        // The clearance stays with the fetcher, whatever the page (D-049).
        let mut response = response;
        let clearance = response.clearance.take();
        let detected_waf = classify_waf(response.status, &response.headers, &response.body);
        let detected_challenge =
            detected_waf.is_some() || challenge_detected(&response.headers, &response.body);
        if let Some(vendor) = detected_waf {
            *waf_vendor = Some(vendor);
        } else if let Some(clearance) = clearance {
            if (200..300).contains(&response.status)
                && waf::classify_waf(response.status, &response.headers, &response.body).is_none()
            {
                let rendered = content_text_len(&response.body).unwrap_or_default();
                self.clearances
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .store(clearance, &req.url, rendered);
            }
        }
        // LimitBreak challenge_hook runs ONLY when a challenge is detected (#47, #106).
        if detected_challenge {
            if let Some(solved) = self.try_challenge_hook(req, tier, &response).await? {
                response = solved;
            }
        }
        // A HEAD response has no body by definition; every other 2xx candidate
        // must carry content the caller can actually use.
        if req.method != "HEAD" && (200..300).contains(&response.status) {
            if tier == FetchTier::Http
                && content::is_direct_markdown_response(
                    response.status,
                    &response.headers,
                    &response.body,
                    &response.final_url,
                )
            {
                Self::mark_direct_markdown_source(&mut response);
                return Ok(response);
            }
            if !content::is_non_html_api_or_markdown(&response.headers) {
                if let Ok(decoded) = ContentInput::from(&response).decode_source() {
                    if let Some(fs) =
                        frameset::fetch_frameset_html(&self.http, &decoded, &response.final_url)
                            .await
                    {
                        response.body = fs.combined_html.into_bytes();
                        response
                            .headers
                            .retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
                        response
                            .headers
                            .push(("Content-Type".into(), "text/html; charset=utf-8".into()));
                        response.frames = fs.frames;
                    }
                }
            }
            if let Some(error) = content_defect(
                response.status,
                &response.headers,
                &response.body,
                response.tier,
                &response.final_url,
            ) {
                // Tier 1.5 SSR hydration fast-path: empty JS shells
                // (`NeedsRendering` / `Empty`) that carry rich embedded SSR
                // payloads (`__NEXT_DATA__`, `__next_f`, `__remixContext`,
                // `__sveltekit_`, `__NUXT__`, `window.__INITIAL_STATE__`,
                // rich JSON-LD) hydrate directly on the HTTP tier.
                if tier == FetchTier::Http
                    && matches!(
                        error.kind,
                        FetchErrorKind::NeedsRendering | FetchErrorKind::Empty
                    )
                    && Self::try_hydrate_ssr_response(&mut response)
                {
                    attach_warnings(&mut response);
                    return Ok(response);
                }
                return Err(error);
            }
            if tier == FetchTier::Http {
                Self::maybe_attach_primary_source_meta(&mut response);
            }
            attach_warnings(&mut response);
        }
        Ok(response)
    }

    /// Rung 0: Attempt to serve the request directly from a distilled JSON API
    /// playbook over pure HTTP/2 without launching a browser (#287).
    /// On failure (401/403, schema drift, empty body, transport error), records
    /// the failure in [`DistillStore`] and returns `None` so the caller falls
    /// back seamlessly to the standard acquisition ladder.
    async fn try_distilled_rung0(&self, request: &HttpRequest) -> Option<FetchResponse> {
        if request.method != "GET" || request.body.is_some() {
            return None;
        }
        let store = self.distill_store.as_ref()?;
        let playbook = store.find_active_for_url(&request.url)?;
        let budget = self.overall_budget();
        match tokio::time::timeout(
            budget,
            crate::distill::execute_distilled_playbook_with_clearances(
                &self.http,
                &self.rate_limiter,
                Some(&self.clearances),
                &playbook,
                &request.url,
                &request.headers,
            ),
        )
        .await
        {
            Ok(Ok(replay)) => {
                let _ = store.record_success(&playbook.id);
                Some(replay.response)
            }
            Ok(Err(err)) => {
                let _ = store.record_failure(&playbook.id, &err.to_string());
                None
            }
            Err(_) => {
                let _ = store.record_failure(&playbook.id, "distilled Rung 0 timed out");
                None
            }
        }
    }

    /// API Layer: Attempt to serve the request using a compiled HAR-to-API
    /// [`SiteAdapter`] above the HTTP/browser ladder (#309).
    ///
    /// Records success and failure outcomes into domain learning stats, and
    /// returns `None` on schema drift, auth rejection, empty payload, or timeout
    /// so `auto` falls back automatically to the existing HTTP/browser tiers.
    async fn try_har_adapter(&self, request: &HttpRequest) -> Option<FetchResponse> {
        if request.method != "GET" || request.body.is_some() {
            return None;
        }
        let store = self.adapter_store.as_ref()?;
        let (adapter, _) = store.find_for_url(&request.url).ok()??;
        let started = Instant::now();
        let budget = self.overall_budget();
        let opts = crate::har_adapter::AdapterRunOptions {
            target_url: None,
            max_pages: 1,
            extra_headers: request
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        };
        match tokio::time::timeout(
            budget,
            crate::har_adapter::execute_adapter(&self.http, &adapter, &opts),
        )
        .await
        {
            Ok(Ok(result)) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let html = crate::har_adapter::render_items_html(&adapter, &result.items);
                let text_chars = result.markdown.chars().count() as u64;
                self.record_request_outcome(
                    &request.url,
                    FetchTier::Http,
                    BanditArm::Http,
                    true,
                    elapsed_ms,
                    text_chars,
                    BlockKind::None,
                )
                .await;
                let mut fetch_response = FetchResponse::new(
                    200,
                    request.url.clone(),
                    vec![(
                        "content-type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    )],
                    html.into_bytes(),
                    FetchTier::Http,
                );
                fetch_response.protocol = Some("HTTP (har_adapter)".to_owned());
                fetch_response.source = Some(ResponseSource {
                    url: result.final_url,
                    via: "har_adapter".to_owned(),
                    alternate_id: Some(adapter.id),
                });
                Some(fetch_response)
            }
            Ok(Err(broken)) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let block_kind = if broken
                    .drifts
                    .iter()
                    .any(|d| d.kind == crate::har_adapter::DriftKind::HttpAuthError)
                {
                    BlockKind::HttpRefusal
                } else if broken
                    .drifts
                    .iter()
                    .any(|d| d.kind == crate::har_adapter::DriftKind::TransportError)
                {
                    BlockKind::Transport
                } else {
                    BlockKind::ThinContent
                };
                self.record_request_outcome(
                    &request.url,
                    FetchTier::Http,
                    BanditArm::Http,
                    false,
                    elapsed_ms,
                    0,
                    block_kind,
                )
                .await;
                None
            }
            Err(_) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                self.record_request_outcome(
                    &request.url,
                    FetchTier::Http,
                    BanditArm::Http,
                    false,
                    elapsed_ms,
                    0,
                    BlockKind::Timeout,
                )
                .await;
                None
            }
        }
    }
}
