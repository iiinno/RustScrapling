//! HTTP execution, proxy/IP-family pooling, client redirect checks, and
//! playbook alternate-endpoint helpers on [`Fetcher`], split out of `lib.rs` (#187).

use crate::escalate::*;
use crate::*;

impl Fetcher {
    /// Match a playbook for alternate resolution: LimitBreak playbooks take
    /// precedence, then explicit `with_playbooks`, then bundled built-ins.
    pub(crate) fn match_playbook_for_alternates(&self, host: &str) -> Option<&CompiledPlaybook> {
        if let Some(lb) = &self.limitbreak {
            if let Some(pb) = lb.match_playbook_host(host) {
                return Some(pb);
            }
        }
        if let Some(pb_idx) = &self.playbooks {
            if let Some(pb) = pb_idx.match_host(host) {
                return Some(pb);
            }
        }
        playbook::builtin_playbook_index().match_host(host)
    }

    pub(crate) async fn try_learned_alternate(
        &self,
        request: &HttpRequest,
        host: &str,
        learned_id: &str,
    ) -> Option<FetchResponse> {
        let pb = self.match_playbook_for_alternates(host)?;
        let (idx, rule) = pb
            .spec
            .alternates
            .iter()
            .enumerate()
            .find(|(idx, r)| r.effective_id(*idx) == learned_id)?;
        let alt_id = rule.effective_id(idx);
        let alt_url = playbook::rewrite_alternate_url(rule, &request.url, None)?;
        self.fetch_alternate_candidate(request, rule, &alt_id, &alt_url)
            .await
    }

    pub(crate) async fn maybe_fallback_alternates(
        &self,
        request: &HttpRequest,
        host: &str,
        outcome: Result<FetchResponse, FetchError>,
        skip_alternate_id: Option<&str>,
    ) -> Result<FetchResponse, FetchError> {
        if request.method != "GET" || request.body.is_some() {
            return outcome;
        }
        match outcome {
            Ok(resp) => {
                let blocked = self.options.detect_blocks && resp.blocked();
                let thin = (200..300).contains(&resp.status)
                    && self.options.detect_blocks
                    && content_text_len(&resp.body).is_some_and(|v| v < MIN_USEFUL_TEXT);
                if !blocked && !thin {
                    return Ok(resp);
                }
                let html_hint = String::from_utf8_lossy(&resp.body).into_owned();
                let synthetic_err = blocked.then(|| {
                    FetchError::new(
                        FetchErrorKind::Blocked,
                        format!("HTTP {} blocked", resp.status),
                        String::new(),
                    )
                    .with_status(resp.status)
                    .with_final_url(resp.final_url.clone())
                });
                if let Some(alt) = self
                    .try_playbook_alternates(
                        request,
                        host,
                        synthetic_err.as_ref(),
                        thin,
                        Some(&html_hint),
                        skip_alternate_id,
                    )
                    .await
                {
                    return Ok(alt);
                }
                Ok(resp)
            }
            Err(err) => {
                if let Some(alt) = self
                    .try_playbook_alternates(
                        request,
                        host,
                        Some(&err),
                        false,
                        None,
                        skip_alternate_id,
                    )
                    .await
                {
                    return Ok(alt);
                }
                Err(err)
            }
        }
    }

    pub(crate) async fn try_playbook_alternates(
        &self,
        request: &HttpRequest,
        host: &str,
        primary_error: Option<&FetchError>,
        primary_thin: bool,
        primary_html: Option<&str>,
        skip_alternate_id: Option<&str>,
    ) -> Option<FetchResponse> {
        if request.method != "GET" || request.body.is_some() {
            return None;
        }
        let mut candidates: Vec<(String, AlternateRule, String)> = Vec::new();
        let mut has_amp_rule = false;
        if let Some(pb) = self.match_playbook_for_alternates(host) {
            for (idx, rule) in pb.spec.alternates.iter().enumerate() {
                if rule.format == AlternateFormat::AmpHtml
                    || rule.rewrite.eq_ignore_ascii_case("amphtml")
                {
                    has_amp_rule = true;
                }
                if !rule.when.matches(primary_error, primary_thin) {
                    continue;
                }
                let alt_id = rule.effective_id(idx);
                if skip_alternate_id == Some(alt_id.as_str()) {
                    continue;
                }
                if let Some(alt_url) =
                    playbook::rewrite_alternate_url(rule, &request.url, primary_html)
                {
                    candidates.push((alt_id, rule.clone(), alt_url));
                }
            }
        }
        if !has_amp_rule && skip_alternate_id != Some("amphtml") {
            if let Some(html) = primary_html {
                if let Some(amp_url) = playbook::discover_amphtml_url(html, &request.url) {
                    let rule = AlternateRule {
                        id: "amphtml".to_owned(),
                        rewrite: "amphtml".to_owned(),
                        format: AlternateFormat::AmpHtml,
                        when: AlternateTrigger::BlockedOrTimeout,
                    };
                    if rule.when.matches(primary_error, primary_thin) {
                        candidates.push(("amphtml".to_owned(), rule, amp_url));
                    }
                }
            }
        }
        for (alt_id, rule, alt_url) in candidates {
            if let Some(resp) = self
                .fetch_alternate_candidate(request, &rule, &alt_id, &alt_url)
                .await
            {
                return Some(resp);
            }
        }
        None
    }

    pub(crate) async fn fetch_alternate_candidate(
        &self,
        original: &HttpRequest,
        rule: &AlternateRule,
        alt_id: &str,
        alt_url: &str,
    ) -> Option<FetchResponse> {
        let mut alt_req = HttpRequest::get(alt_url);
        for (k, v) in &original.headers {
            if k.eq_ignore_ascii_case("user-agent") || k.eq_ignore_ascii_case("accept-language") {
                alt_req.headers.insert(k.clone(), v.clone());
            }
        }
        match rule.format {
            AlternateFormat::Json | AlternateFormat::Oembed => {
                alt_req
                    .headers
                    .insert("Accept".to_owned(), "application/json".to_owned());
            }
            AlternateFormat::Rss => {
                alt_req.headers.insert(
                    "Accept".to_owned(),
                    "application/atom+xml, application/rss+xml, application/xml, text/xml"
                        .to_owned(),
                );
            }
            AlternateFormat::Html | AlternateFormat::AmpHtml => {}
        }
        // Cap each individual alternate candidate and skip 429 retry backoff so
        // a rate-limited or stalled endpoint (e.g. `.json` returning 429) fails
        // over immediately to subsequent alternates (`.rss`, `old.reddit.com`)
        // instead of burning several seconds in retry sleeps (#85).
        const ALTERNATE_CANDIDATE_TIMEOUT: Duration = Duration::from_secs(8);
        let candidate_timeout = self.overall_budget().min(ALTERNATE_CANDIDATE_TIMEOUT);
        let started = Instant::now();
        let outcome =
            match tokio::time::timeout(candidate_timeout, self.http_request_once(&alt_req)).await {
                Ok(res) => res,
                Err(_) => {
                    let ms = started.elapsed().as_millis() as u64;
                    self.record_alternate_outcome(&original.url, alt_id, false, ms)
                        .await;
                    return None;
                }
            };
        let ms = started.elapsed().as_millis() as u64;
        let Ok(mut resp) = outcome else {
            self.record_alternate_outcome(&original.url, alt_id, false, ms)
                .await;
            return None;
        };
        if !(200..300).contains(&resp.status) || (self.options.detect_blocks && resp.blocked()) {
            self.record_alternate_outcome(&original.url, alt_id, false, ms)
                .await;
            return None;
        }
        let Ok((formatted_body, formatted_headers)) = playbook::format_alternate_payload(
            rule.format,
            &resp.body,
            &resp.headers,
            &resp.final_url,
            alt_id,
        ) else {
            self.record_alternate_outcome(&original.url, alt_id, false, ms)
                .await;
            return None;
        };
        if content_defect(
            resp.status,
            &formatted_headers,
            &formatted_body,
            resp.tier,
            &resp.final_url,
        )
        .is_some()
        {
            self.record_alternate_outcome(&original.url, alt_id, false, ms)
                .await;
            return None;
        }
        resp.body = formatted_body;
        resp.headers = formatted_headers;
        resp.source = Some(ResponseSource::alternate(resp.final_url.clone(), alt_id));
        self.record_alternate_outcome(&original.url, alt_id, true, ms)
            .await;
        Some(resp)
    }

    /// Apply matched LimitBreak playbook headers and return its `preferred_tier`
    /// when LimitBreak is enabled. Does zero work when LimitBreak is disabled.
    pub(crate) fn apply_limitbreak_playbook(
        &self,
        host: &str,
        request: &mut HttpRequest,
    ) -> Option<FetchTier> {
        let lb = self.limitbreak.as_ref()?;
        let playbook = lb.match_playbook_host(host)?;
        for (name, value) in &playbook.spec.headers {
            if !request
                .headers
                .keys()
                .any(|existing| existing.eq_ignore_ascii_case(name))
            {
                request.headers.insert(name.clone(), value.clone());
            }
        }
        playbook.preferred_tier
    }

    pub(crate) fn http_client_for_proxy(&self, proxy: &str) -> Result<HttpClient, FetchError> {
        if let Some(cache) = &self.proxy_clients {
            if let Ok(map) = cache.lock() {
                if let Some(client) = map.get(proxy) {
                    return Ok(client.clone());
                }
            }
        }
        let client = self
            .http
            .with_proxy(proxy)
            .map_err(FetchError::from)?
            .without_rate_limit_retries();
        if let Some(cache) = &self.proxy_clients {
            if let Ok(mut map) = cache.lock() {
                map.entry(proxy.to_owned())
                    .or_insert_with(|| client.clone());
            }
        }
        Ok(client)
    }

    pub(crate) fn http_client_for_ip_family(
        &self,
        family: IpFamily,
    ) -> Result<HttpClient, FetchError> {
        if let Ok(map) = self.ip_family_clients.lock() {
            if let Some(client) = map.get(&family) {
                return Ok(client.clone());
            }
        }
        let client = self.http.with_ip_family(family).map_err(FetchError::from)?;
        if let Ok(mut map) = self.ip_family_clients.lock() {
            map.entry(family).or_insert_with(|| client.clone());
        }
        Ok(client)
    }

    pub(crate) async fn send_direct_http(
        &self,
        req: &HttpRequest,
    ) -> Result<FetchResponse, FetchError> {
        let opts = self.http.options();
        let has_proxy =
            opts.proxy.is_some() || !opts.proxies.is_empty() || opts.proxy_rotator.is_some();
        let preferred = if !has_proxy && opts.ip_family.is_none() {
            self.learned_ip_family(&req.url).await
        } else {
            None
        };
        let client = match preferred {
            Some(family) => self.http_client_for_ip_family(family)?,
            None => self.http.clone(),
        };
        let resp = client
            .request(req.clone())
            .await
            .map_err(FetchError::from)?;
        if resp.ip_family_failed_over {
            if let Some(working) = resp.ip_family {
                self.record_ip_family(&req.url, working).await;
            }
        }
        Ok(FetchResponse::from(resp))
    }

    pub(crate) async fn http_request_once(
        &self,
        req: &HttpRequest,
    ) -> Result<FetchResponse, FetchError> {
        let Some(lb) = &self.limitbreak else {
            return self.send_direct_http(req).await;
        };
        let opts = self.http.options();
        if opts.direct || opts.block_internal_destinations || opts.proxy.is_some() {
            return self.send_direct_http(req).await;
        }
        // Two-class on-demand sticky residential escalation (#69): normal hosts
        // stay Direct; only WAF refusals (403/429/challenge) pin a host to a
        // residential proxy preserving clearance egress affinity.
        if lb.proxies().is_empty() && lb.sticky_router().is_configured() {
            let host = domain(&req.url).unwrap_or_default();
            if let (ProxyClass::StickyResidential, Some(proxy)) =
                lb.sticky_router().resolve_for_host(&host)
            {
                let client = self.http_client_for_proxy(&proxy)?;
                let resp = client
                    .request(req.clone())
                    .await
                    .map_err(FetchError::from)?;
                return Ok(FetchResponse::from(resp));
            }
            let direct_resp = self.send_direct_http(req).await?;
            let needs_sticky = matches!(direct_resp.status, 403 | 429)
                || blocked_page(direct_resp.status, &direct_resp.body)
                || challenge_detected(&direct_resp.headers, &direct_resp.body);
            if needs_sticky {
                if let Some(proxy) = lb
                    .sticky_router()
                    .escalate_host(&host, format!("http_{}", direct_resp.status))
                {
                    let client = self.http_client_for_proxy(&proxy)?;
                    if let Ok(resp) = client.request(req.clone()).await {
                        return Ok(FetchResponse::from(resp));
                    }
                }
            }
            return Ok(direct_resp);
        }
        if lb.proxies().is_empty() {
            return self.send_direct_http(req).await;
        }
        let Some(selection) = lb.select_proxy().map_err(FetchError::from)? else {
            return self.send_direct_http(req).await;
        };
        let max_attempts = lb.profile_spec().max_blocked_retries.unwrap_or(1).max(1) as usize;
        let candidates = &selection.ranked[..selection.ranked.len().min(max_attempts)];
        let mut last_error: Option<FetchError> = None;
        for (idx, proxy) in candidates.iter().enumerate() {
            let is_last = idx + 1 == candidates.len();
            let client = self.http_client_for_proxy(proxy)?;
            let started = Instant::now();
            match client.request(req.clone()).await {
                Ok(resp) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let ok = (200..400).contains(&resp.status)
                        && !blocked_page(resp.status, &resp.body)
                        && !challenge_detected(&resp.headers, &resp.body);
                    lb.report_proxy(proxy, ok, elapsed_ms)
                        .map_err(FetchError::from)?;
                    if ok || is_last {
                        return Ok(FetchResponse::from(resp));
                    }
                }
                Err(err) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    lb.report_proxy(proxy, false, elapsed_ms)
                        .map_err(FetchError::from)?;
                    let fetch_err = FetchError::from(err);
                    let retryable = matches!(
                        fetch_err.kind,
                        FetchErrorKind::Proxy
                            | FetchErrorKind::Timeout
                            | FetchErrorKind::ConnectionRefused
                            | FetchErrorKind::ConnectionReset
                            | FetchErrorKind::UnexpectedEof
                            | FetchErrorKind::Transport
                            | FetchErrorKind::Dns
                            | FetchErrorKind::Blocked
                    );
                    if !retryable || is_last {
                        return Err(fetch_err);
                    }
                    last_error = Some(fetch_err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            FetchError::new(
                FetchErrorKind::Proxy,
                "all LimitBreak proxy candidates failed",
                "Check configured LimitBreak proxies",
            )
        }))
    }

    pub(crate) async fn http_request(
        &self,
        req: &HttpRequest,
    ) -> Result<FetchResponse, FetchError> {
        let budget = self
            .options
            .request_budget
            .unwrap_or_else(|| self.http.options().timeout);
        let deadline = tokio::time::Instant::now() + budget;
        self.http_request_until(req, deadline).await
    }

    pub(crate) async fn http_request_until(
        &self,
        req: &HttpRequest,
        async_deadline: tokio::time::Instant,
    ) -> Result<FetchResponse, FetchError> {
        let host = domain(&req.url)?;
        let deadline = async_deadline.into_std();
        let retry_allowed = self.http.options().retry_non_idempotent
            || matches!(
                req.method.to_ascii_uppercase().as_str(),
                "GET" | "HEAD" | "OPTIONS" | "PUT" | "DELETE"
            );
        let max_retries = self.options.max_rate_limit_retries;

        let mut total_attempts: u32 = 0;
        let mut rate_limit_waits: u32 = 0;
        let mut rate_limit_wait_ms: u64 = 0;

        for rl_attempt in 0..=max_retries {
            if async_deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .is_zero()
            {
                return Err(FetchError::new(
                    FetchErrorKind::Timeout,
                    "HTTP request exceeded remaining deadline",
                    "Increase --timeout or retry later",
                )
                .with_deadline(DEADLINE_TIER_HTTP.to_owned()));
            }
            let (permit, pace_waits, pace_wait_ms) = self
                .rate_limiter
                .acquire(&host, deadline)
                .await
                .map_err(|exceeded| {
                    rate_limited_error(
                        None,
                        Some(rate_limit::duration_to_retry_after_secs(
                            exceeded.required_wait,
                        )),
                        "rate-limit wait exceeds remaining request deadline",
                    )
                })?;
            rate_limit_waits = rate_limit_waits.saturating_add(pace_waits);
            rate_limit_wait_ms = rate_limit_wait_ms.saturating_add(pace_wait_ms);

            let req_started = Instant::now();
            let result = tokio::time::timeout_at(async_deadline, self.http_request_once(req))
                .await
                .unwrap_or_else(|_| {
                    Err(FetchError::new(
                        FetchErrorKind::Timeout,
                        "HTTP request exceeded remaining deadline",
                        "Increase --timeout or retry later",
                    )
                    .with_deadline(DEADLINE_TIER_HTTP.to_owned()))
                });
            let req_latency = req_started.elapsed();
            drop(permit);

            let mut resp = result?;
            total_attempts = total_attempts.saturating_add(resp.attempt_metadata.total.max(1));

            if matches!(resp.status, 429 | 503) {
                // Keep WAF-triggered 429/503 responses classified as Blocked
                // with `waf_vendor` rather than treating them as plain rate limits.
                if waf::classify_waf(resp.status, &resp.headers, &resp.body).is_some() {
                    resp.attempt_metadata = AttemptMetadata {
                        total: total_attempts,
                        rate_limit_waits,
                        rate_limit_wait_ms,
                    };
                    return Ok(resp);
                }

                let retry_after = rate_limit::parse_retry_after(&resp.headers);
                let retry_after_s = retry_after.map(rate_limit::duration_to_retry_after_secs);
                let aimd_wait = self.rate_limiter.record_rate_limited(&host, retry_after);
                let required_wait = retry_after.unwrap_or(aimd_wait);
                let remaining = deadline.saturating_duration_since(Instant::now());

                if required_wait > remaining {
                    return Err(rate_limited_error(
                        Some(resp.status),
                        retry_after_s,
                        format!(
                            "HTTP {} Retry-After ({}s) exceeds remaining request deadline",
                            resp.status,
                            rate_limit::duration_to_retry_after_secs(required_wait)
                        ),
                    ));
                }

                if rl_attempt < max_retries && retry_allowed {
                    if !required_wait.is_zero() {
                        let wait_started = Instant::now();
                        tokio::time::sleep(required_wait).await;
                        let waited =
                            wait_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                        rate_limit_wait_ms = rate_limit_wait_ms.saturating_add(waited);
                    }
                    rate_limit_waits = rate_limit_waits.saturating_add(1);
                    continue;
                }

                if resp.status == 429 || retry_after.is_some() {
                    return Err(rate_limited_error(
                        Some(resp.status),
                        retry_after_s,
                        format!("Source rate-limited the request (HTTP {})", resp.status),
                    ));
                }

                resp.attempt_metadata = AttemptMetadata {
                    total: total_attempts,
                    rate_limit_waits,
                    rate_limit_wait_ms,
                };
                return Ok(resp);
            }

            if (200..400).contains(&resp.status) {
                self.rate_limiter
                    .record_success_with_latency(&host, req_latency);
            }
            resp.attempt_metadata = AttemptMetadata {
                total: total_attempts,
                rate_limit_waits,
                rate_limit_wait_ms,
            };
            return Ok(resp);
        }

        Err(rate_limited_error(
            Some(429),
            None,
            "Source rate-limited the request after retries",
        ))
    }

    /// Follow immediate/short-delay `<meta http-equiv="refresh">` and trivial
    /// redirect-only JS stubs directly on the HTTP tier (up to
    /// [`MAX_CLIENT_REDIRECT_HOPS`]), enforcing D-042 SSRF / `safe_redirects`
    /// checks and loop detection.
    pub(crate) async fn http_request_following_client_redirects(
        &self,
        req: &HttpRequest,
    ) -> Result<FetchResponse, FetchError> {
        let budget = self
            .options
            .request_budget
            .unwrap_or_else(|| self.http.options().timeout);
        let deadline = tokio::time::Instant::now() + budget;
        self.http_request_following_client_redirects_until(req, deadline)
            .await
    }

    pub(crate) async fn http_request_following_client_redirects_until(
        &self,
        req: &HttpRequest,
        deadline: tokio::time::Instant,
    ) -> Result<FetchResponse, FetchError> {
        let mut current_req = req.clone();
        let origin = Url::parse(&req.url).ok();
        let mut visited = HashSet::new();
        if let Some(norm) = normalize_redirect_url(&current_req.url) {
            visited.insert(norm);
        }

        let mut response = self.http_request_until(&current_req, deadline).await?;
        if !self.http.options().follow_redirects || !current_req.method.eq_ignore_ascii_case("GET")
        {
            return Ok(response);
        }

        for hop in 0..=MAX_CLIENT_REDIRECT_HOPS {
            if let Some(norm) = normalize_redirect_url(&response.final_url) {
                visited.insert(norm);
            }
            if !(200..300).contains(&response.status)
                || blocked_page(response.status, &response.body)
                || challenge_detected(&response.headers, &response.body)
            {
                return Ok(response);
            }
            let Some(raw_target) = content::detect_client_redirect(
                &response.headers,
                &response.body,
                &response.final_url,
            ) else {
                return Ok(response);
            };
            let Ok(base) = Url::parse(&response.final_url) else {
                return Ok(response);
            };
            let Ok(next) = base.join(raw_target.trim()) else {
                return Ok(response);
            };
            if !matches!(next.scheme(), "http" | "https")
                || !next.username().is_empty()
                || next.password().is_some()
            {
                return Err(FetchError::new(
                    FetchErrorKind::Blocked,
                    "client-side redirect to a non-HTTP or credential-bearing URL was refused",
                    "respect the source access restrictions",
                ));
            }
            if hop >= MAX_CLIENT_REDIRECT_HOPS {
                return Err(FetchError::new(
                    FetchErrorKind::InvalidRequest,
                    format!("maximum of {MAX_CLIENT_REDIRECT_HOPS} client-side redirects exceeded"),
                    "Check for a client-side redirect loop",
                ));
            }
            let next_norm = strip_fragment(&next);
            if visited.contains(&next_norm) {
                return Err(FetchError::new(
                    FetchErrorKind::InvalidRequest,
                    "client-side redirect loop detected",
                    "Check for a circular meta refresh or JavaScript redirect",
                ));
            }
            tokio::time::timeout_at(deadline, self.check_client_redirect_target(&next))
                .await
                .map_err(|_| {
                    FetchError::new(
                        FetchErrorKind::Timeout,
                        "HTTP redirect check exceeded remaining deadline",
                        "Increase --timeout or retry later",
                    )
                    .with_deadline(DEADLINE_TIER_HTTP.to_owned())
                })??;
            if origin.as_ref().map(Url::origin) != Some(next.origin()) {
                current_req.headers.retain(|name, _| {
                    !name.eq_ignore_ascii_case("authorization")
                        && !name.eq_ignore_ascii_case("cookie")
                });
            }
            visited.insert(next_norm);
            current_req.url = next.to_string();
            response = self.http_request_until(&current_req, deadline).await?;
        }
        Ok(response)
    }

    pub(crate) async fn check_client_redirect_target(&self, next: &Url) -> Result<(), FetchError> {
        let opts = self.http.options();
        if opts.block_internal_destinations {
            return self
                .http
                .check_destination(next.as_str())
                .await
                .map_err(FetchError::from);
        }
        if !opts.safe_redirects {
            return Ok(());
        }
        let raw_host = next.host_str().ok_or_else(|| {
            FetchError::new(
                FetchErrorKind::InvalidRequest,
                "URL has no host",
                "provide an absolute HTTP(S) URL",
            )
        })?;
        let host = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let allowed = opts.allowed_internal_hosts.iter().any(|allowed_host| {
            allowed_host
                .trim_end_matches('.')
                .eq_ignore_ascii_case(&host)
        });
        let refusal = || {
            FetchError::new(FetchErrorKind::Blocked, "redirect to an internal or private address was refused (follow_redirects=\"safe\")"
                    , "respect the source access restrictions")
        };
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            if !allowed && rustscrapling_http::is_internal_address(ip) {
                return Err(refusal());
            }
            return Ok(());
        }
        let port = next.port_or_known_default().unwrap_or(443);
        let addresses: Vec<std::net::SocketAddr> =
            if let Some(resolver) = &opts.destination_resolver {
                resolver
                    .resolve(&host, port)
                    .await
                    .map_err(FetchError::from)?
            } else {
                tokio::net::lookup_host((host.as_str(), port))
                    .await
                    .map_err(|_| {
                        FetchError::new(
                            FetchErrorKind::Dns,
                            format!("could not resolve {host}"),
                            "check request and network",
                        )
                    })?
                    .collect()
            };
        if addresses.is_empty() {
            return Err(FetchError::new(
                FetchErrorKind::Dns,
                format!("could not resolve {host}"),
                "check request and network",
            ));
        }
        if !allowed
            && addresses
                .iter()
                .any(|addr| rustscrapling_http::is_internal_address(addr.ip()))
        {
            return Err(refusal());
        }
        Ok(())
    }
}
