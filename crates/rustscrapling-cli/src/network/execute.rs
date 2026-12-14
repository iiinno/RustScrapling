//! Request, tiered-fetch, and local/remote markdown execution pipelines.

use std::time::{Duration, Instant};

use rustscrapling_daemon::FetchTier as DaemonTier;
use rustscrapling_extract::{extract, extract_pdf_page, is_pdf, ExtractOptions, PdfExtractOptions};
use rustscrapling_fetch::{
    ContentInput, DecodedContent, FetchErrorKind, FetchOptions as FetchPolicy, FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpRequest};
use serde_json::{json, Value};

use crate::browser_adapter::BrowserLane;

use super::daemon_bridge::request_via_daemon;
use super::format::{
    emit_output, inject_extracted_charts, inject_extracted_tables, inject_page_links,
    response_document, shrink_contents, validate_and_extract,
};
use super::media_fastpath::{fetch_youtube_media_fast_path, upgrade_media_http_response};
use super::options::{
    attach_archive_metadata, attach_mirror_metadata, attach_native_markdown_metadata,
    auto_cli_http_tier_budget, browser_init_script, browser_lane_fingerprint_with_persona,
    compose_browser_init_script, error, failure, fetch_error, fetch_error_with_proxy_context,
    has_effective_proxy, over_budget, pdf_cli_error, refuse_browser_only_options,
    resolve_adapter_store, resolve_distill_store, resolve_fingerprint_with_persona,
    resolve_mirror_router, resolve_persona, should_negotiate_markdown,
    transport_options_with_persona,
};
use super::{OutputFormat, RequestOptions};

pub fn run_request(method: &str, target: &str, options: &RequestOptions) -> Result<(), String> {
    run_request_with_markdown_preference(method, target, options, false)
}

fn run_request_with_markdown_preference(
    method: &str,
    target: &str,
    options: &RequestOptions,
    prefer_markdown: bool,
) -> Result<(), String> {
    let (mut document, decoded, body) =
        execute_request(method, target, options, prefer_markdown, None)?;
    if options.output_controls.wants_links() && decoded.binary.is_none() {
        inject_page_links(&mut document, &body);
    }
    if options.output_controls.tables && decoded.binary.is_none() {
        inject_extracted_tables(&mut document, &body, None)?;
    }
    if options.output_controls.charts && decoded.binary.is_none() {
        inject_extracted_charts(&mut document, &body)?;
    }
    emit_output(
        document,
        options,
        decoded.extracted.as_ref(),
        decoded.binary.as_ref().map(|info| (info, body.as_slice())),
    )
}

pub(crate) fn fetch_request_document_with_rate_limiter(
    method: &str,
    target: &str,
    options: &RequestOptions,
    rate_limiter: Option<&rustscrapling_fetch::HostRateController>,
) -> Result<Value, String> {
    let (mut document, decoded, body) =
        execute_request(method, target, options, false, rate_limiter)?;
    if options.output_controls.wants_links() && decoded.binary.is_none() {
        inject_page_links(&mut document, &body);
    }
    if options.output_controls.tables && decoded.binary.is_none() {
        inject_extracted_tables(&mut document, &body, None)?;
    }
    if options.output_controls.charts && decoded.binary.is_none() {
        inject_extracted_charts(&mut document, &body)?;
    }
    if options.output_controls.is_active() || options.query.is_some() {
        let _ = crate::output_controls::apply(
            &mut document,
            &options.output_controls,
            OutputFormat::Json,
            options.query.as_deref(),
        )?;
    }
    if matches!(options.format, OutputFormat::Md | OutputFormat::Text) {
        Ok(document)
    } else {
        bound_document_if_requested(document, options.max_chars)
    }
}

fn execute_request(
    method: &str,
    target: &str,
    options: &RequestOptions,
    prefer_markdown: bool,
    rate_limiter: Option<&rustscrapling_fetch::HostRateController>,
) -> Result<(Value, DecodedContent, Vec<u8>), String> {
    refuse_browser_only_options(options)?;
    options.output_controls.check_options(options.format)?;
    let lb = options.limitbreak.resolve()?;
    if options.timeout == 0 {
        return Err(error(
            "invalid_request",
            "timeout must be positive",
            "Set --timeout to a positive number",
        ));
    }
    if method == "GET" {
        return crate::fetch_handler::run_with_fetch_handler(target, "http", options, || {
            execute_request_inner(method, target, options, prefer_markdown, rate_limiter, lb)
        });
    }
    execute_request_inner(method, target, options, prefer_markdown, rate_limiter, lb)
}

fn execute_request_inner(
    method: &str,
    target: &str,
    options: &RequestOptions,
    prefer_markdown: bool,
    rate_limiter: Option<&rustscrapling_fetch::HostRateController>,
    lb: Option<std::sync::Arc<rustscrapling_fetch::LimitBreakRuntime>>,
) -> Result<(Value, DecodedContent, Vec<u8>), String> {
    let total_started = Instant::now();
    let vault_auth = match options.vault_profile.as_deref() {
        Some(profile) => Some(crate::vault::resolve_profile_for_request(
            profile,
            options.vault_path.as_deref(),
            method,
            target,
            options.data.is_some(),
        )?),
        None => None,
    };
    let persona = resolve_persona(
        options,
        vault_auth.as_ref().and_then(|va| va.persona.as_deref()),
    )?;
    let fingerprint = resolve_fingerprint_with_persona(options, persona.as_ref().map(|(p, _)| p));
    if method == "GET" && crate::sources_media::is_youtube_target(target) {
        return fetch_youtube_media_fast_path(target, options);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| error("transport", &e.to_string(), "Check the runtime"))?;
    let total = Duration::from_secs(options.timeout);
    let mirror_router = resolve_mirror_router(options)?;
    let distill_store = resolve_distill_store(options);
    let adapter_store = resolve_adapter_store(options);
    type HttpExecOutcome = (
        rustscrapling_http::HttpResponse,
        Vec<rustscrapling_fetch::FrameSummary>,
        Option<rustscrapling_fetch::ResponseSource>,
        Option<rustscrapling_http::NativeMarkdownSource>,
        Option<rustscrapling_fetch::AttemptMetadata>,
        Option<rustscrapling_fetch::ArchiveMetadata>,
        Option<rustscrapling_fetch::TrustWarmupMetadata>,
        Option<rustscrapling_fetch::MirrorMetadata>,
    );
    let fetch_started = Instant::now();
    let (
        response,
        frames,
        response_source,
        llms_source,
        attempt_meta,
        archive_meta,
        warmup_meta,
        mirror_meta,
    ): HttpExecOutcome = runtime
        .block_on(async {
            let deadline = tokio::time::Instant::now() + total;
            let run_future = async {
                if method == "GET" {
                    if let Some(result) =
                        request_via_daemon(target, options, DaemonTier::Http, lb.as_deref()).await?
                    {
                        return Ok::<_, String>((
                            rustscrapling_http::HttpResponse {
                                status: result.status,
                                final_url: result.final_url,
                                headers: result.headers,
                                body: result.body,
                                http_version: result.protocol.unwrap_or_else(|| "CDP".into()),
                                attempts: 1,
                                http3_attempted: false,
                                ip_family: None,
                                ip_family_failed_over: false,
                            },
                            Vec::new(),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ));
                    }
                }
                let client = HttpClient::new(transport_options_with_persona(
                    options,
                    persona.as_ref().map(|(p, _)| p),
                ))
                .map_err(|err| {
                    error(
                        err.kind.as_str(),
                        &err.message,
                        "Check network/proxy/TLS settings",
                    )
                })?;
                if method == "GET" && options.llms_txt {
                    if let Some((resp, source)) = rustscrapling_http::fetch_llms_txt(
                        &client,
                        target,
                        options.accept_language.as_deref(),
                    )
                    .await
                    {
                        return Ok((resp, Vec::new(), None, Some(source), None, None, None, None));
                    }
                }
                let mut request = HttpRequest::new(method, target);
                if let Some((p, _)) = &persona {
                    p.apply_to_http_request(&mut request);
                } else {
                    fingerprint.apply_to_http_request(&mut request);
                }
                if let Some(ref va) = vault_auth {
                    request = va.apply_to_http_request(request);
                }
                if method == "GET" && should_negotiate_markdown(options, prefer_markdown) {
                    request = request.prefer_markdown();
                }
                if let Some(data) = &options.data {
                    request = request.body(data.as_bytes().to_vec());
                }
                if lb.is_some()
                    || rate_limiter.is_some()
                    || (method == "GET"
                        && (options.archive_fallback
                            || options.warmup
                            || mirror_router.is_some()
                            || distill_store.is_some()
                            || adapter_store.is_some()))
                {
                    let policy = FetchPolicy {
                        timeout: Some(total),
                        request_budget: Some(total),
                        archive_fallback: options.archive_fallback,
                        trust_warmup: options.warmup,
                        ..FetchPolicy::default()
                    };
                    let mut fetcher =
                        Fetcher::new(client, policy).with_fingerprint(fingerprint.clone());
                    if let Some(router) = &mirror_router {
                        fetcher = fetcher.with_mirror_router(std::sync::Arc::clone(router));
                    }
                    if let Some(store) = &distill_store {
                        fetcher = fetcher.with_distill_store(std::sync::Arc::clone(store));
                    }
                    if let Some(store) = &adapter_store {
                        fetcher = fetcher.with_adapter_store(std::sync::Arc::clone(store));
                    }
                    if let Some(lb_runtime) = &lb {
                        fetcher = fetcher.with_limitbreak(std::sync::Arc::clone(lb_runtime));
                    }
                    if let Some(rl) = rate_limiter {
                        fetcher = fetcher.with_rate_limiter(rl.clone());
                    }
                    let resp = fetcher
                        .fetch(request, FetchTier::Http)
                        .await
                        .map_err(fetch_error)?;
                    let attempt_meta = resp.attempt_metadata;
                    return Ok((
                        rustscrapling_http::HttpResponse {
                            status: resp.status,
                            final_url: resp.final_url,
                            headers: resp.headers,
                            body: resp.body,
                            http_version: resp.protocol.unwrap_or_else(|| "HTTP".into()),
                            attempts: resp.attempt_metadata.total.max(resp.attempts.len() as u32),
                            http3_attempted: false,
                            ip_family: None,
                            ip_family_failed_over: false,
                        },
                        resp.frames,
                        resp.source,
                        None,
                        Some(attempt_meta),
                        resp.archive,
                        resp.warmup,
                        resp.mirror,
                    ));
                }
                let mut resp = client.request(request).await.map_err(|err| {
                let hint = if err.is_connection_refused() {
                    "Check that the target host and port are reachable and accepting connections"
                } else {
                    match err.kind {
                        rustscrapling_http::ErrorKind::Proxy => {
                            "Check the configured proxy and credentials"
                        }
                        rustscrapling_http::ErrorKind::Dns => "Check DNS and hostname",
                        rustscrapling_http::ErrorKind::Timeout => {
                            "Increase --timeout or retry later"
                        }
                        rustscrapling_http::ErrorKind::Tls => {
                            "Check CA trust; do not disable certificate verification"
                        }
                        rustscrapling_http::ErrorKind::TlsHandshake
                        | rustscrapling_http::ErrorKind::ConnectionRefused
                        | rustscrapling_http::ErrorKind::ConnectionReset
                        | rustscrapling_http::ErrorKind::UnexpectedEof => err.hint(),
                        _ => "Inspect the URL and retry using another acquisition tier",
                    }
                };
                let deadline = (err.kind == rustscrapling_http::ErrorKind::Timeout)
                    .then_some(rustscrapling_fetch::DEADLINE_TIER_HTTP);
                failure(
                    err.kind.as_str(),
                    &err.message,
                    hint,
                    err.status,
                    None,
                    &[],
                    deadline,
                )
            })?;
                let mut frames = Vec::new();
                if (200..300).contains(&resp.status)
                    && !rustscrapling_http::has_markdown_content_type(&resp.headers)
                {
                    if let Ok(decoded) = ContentInput::from(&resp).decode_source() {
                        if let Some(fs) = rustscrapling_fetch::fetch_frameset_html(
                            &client,
                            &decoded,
                            &resp.final_url,
                        )
                        .await
                        {
                            resp.body = fs.combined_html.into_bytes();
                            resp.headers
                                .retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
                            resp.headers
                                .push(("Content-Type".into(), "text/html; charset=utf-8".into()));
                            frames = fs.frames;
                        }
                    }
                }
                Ok((resp, frames, None, None, None, None, None, None))
            };
            tokio::time::timeout_at(deadline, run_future)
                .await
                .unwrap_or_else(|_| {
                    Err(failure(
                        FetchErrorKind::Timeout.as_str(),
                        &format!(
                            "The acquisition did not finish within --timeout {}s",
                            options.timeout
                        ),
                        "Increase --timeout or retry later",
                        None,
                        None,
                        &[],
                        Some(rustscrapling_fetch::DEADLINE_TIER_HTTP),
                    ))
                })
        })
        .map_err(|err| match &vault_auth {
            Some(va) => va.redact_text(&err),
            None => err,
        })?;
    let mut response = response;
    if let Some(ref va) = vault_auth {
        if matches!(response.status, 401 | 403) {
            return Err(va.session_expired_error(response.status));
        }
        va.redact_response_headers(&mut response.headers);
        va.redact_bytes(&mut response.body);
    }
    if method == "GET" && crate::sources_media::is_media_http_response(&response) {
        return upgrade_media_http_response(&response, options);
    }
    let fetch_ms = fetch_started.elapsed().as_millis() as u64;
    let extract_started = Instant::now();
    let decoded = validate_and_extract(
        ContentInput::from(&response).with_method(method),
        options.query.as_deref(),
    )
    .map_err(|err| match &vault_auth {
        Some(va) => va.redact_text(&err),
        None => err,
    })?;
    let extract_ms = extract_started.elapsed().as_millis() as u64;
    let mut document = response_document(
        &response,
        &decoded.source,
        decoded.extracted.as_ref(),
        decoded.binary.as_ref(),
    );
    let native_md_source =
        llms_source.or_else(|| rustscrapling_http::detect_native_markdown_source(&response));
    attach_native_markdown_metadata(&mut document, &decoded.source, native_md_source);
    attach_archive_metadata(&mut document, archive_meta.as_ref());
    if let Some(warmup) = &warmup_meta {
        document["warmup"] = json!(warmup);
    }
    attach_mirror_metadata(&mut document, mirror_meta.as_ref());
    document["fingerprint"] = json!(fingerprint.metadata());
    if !frames.is_empty() {
        document["frames"] = json!(frames);
    }
    if let Some(source) = response_source {
        document["source"] = serde_json::to_value(source).unwrap_or(Value::Null);
    }
    if let Some(meta) = attempt_meta {
        if meta.rate_limit_waits > 0 {
            document["rate_limit_waits"] = json!(meta.rate_limit_waits);
            document["rate_limit_wait_ms"] = json!(meta.rate_limit_wait_ms);
        }
    }
    let mut warnings = decoded.warnings.clone();
    if let Some((p, audit)) = &persona {
        document["persona"] = json!(p.metadata_from_audit(audit));
        for issue in &audit.issues {
            let msg = format!("persona_{}: {}", issue.code, issue.message);
            if !warnings.contains(&msg) {
                warnings.push(msg);
            }
        }
    }
    if !warnings.is_empty() {
        document["warnings"] = json!(warnings);
    }
    document["limitbreak"] =
        crate::limitbreak::receipt_json(lb.as_deref(), &response.final_url, &decoded.source)?;
    document["stages_ms"] = json!({
        "fetch_ms": fetch_ms,
        "extract_ms": extract_ms,
        "total_ms": total_started.elapsed().as_millis() as u64,
    });
    if let Some(ref va) = vault_auth {
        va.redact_json(&mut document);
        document["vault_auth"] = va.metadata_json();
    }
    Ok((document, decoded, response.body))
}

/// Runs the shared acquisition policy. Without a configured BrowserBackend,
/// blocked HTTP responses are returned as errors, *not* as fake successes.
pub fn run_tier(target: &str, options: &RequestOptions, tier: FetchTier) -> Result<(), String> {
    let (mut document, decoded, body) = execute_tier(target, options, tier, None)?;
    if options.output_controls.wants_links() && decoded.binary.is_none() {
        inject_page_links(&mut document, &body);
    }
    if options.output_controls.tables && decoded.binary.is_none() {
        inject_extracted_tables(&mut document, &body, None)?;
    }
    if options.output_controls.charts && decoded.binary.is_none() {
        inject_extracted_charts(&mut document, &body)?;
    }
    if options.use_brain {
        crate::brain::index_cli_document(
            &document,
            &body,
            decoded.binary.is_some(),
            options.brain_dir.as_deref(),
            options.brain_ttl,
        )?;
    }
    emit_output(
        document,
        options,
        decoded.extracted.as_ref(),
        decoded.binary.as_ref().map(|info| (info, body.as_slice())),
    )
}

pub(crate) fn fetch_tier_document_with_rate_limiter(
    target: &str,
    options: &RequestOptions,
    tier: FetchTier,
    rate_limiter: Option<&rustscrapling_fetch::HostRateController>,
) -> Result<Value, String> {
    let (mut document, decoded, body) = execute_tier(target, options, tier, rate_limiter)?;
    if options.output_controls.wants_links() && decoded.binary.is_none() {
        inject_page_links(&mut document, &body);
    }
    if options.output_controls.tables && decoded.binary.is_none() {
        inject_extracted_tables(&mut document, &body, None)?;
    }
    if options.output_controls.charts && decoded.binary.is_none() {
        inject_extracted_charts(&mut document, &body)?;
    }
    if options.use_brain {
        crate::brain::index_cli_document(
            &document,
            &body,
            decoded.binary.is_some(),
            options.brain_dir.as_deref(),
            options.brain_ttl,
        )?;
    }
    if options.output_controls.is_active() || options.query.is_some() {
        let _ = crate::output_controls::apply(
            &mut document,
            &options.output_controls,
            OutputFormat::Json,
            options.query.as_deref(),
        )?;
    }
    if matches!(options.format, OutputFormat::Md | OutputFormat::Text) {
        Ok(document)
    } else {
        bound_document_if_requested(document, options.max_chars)
    }
}

fn execute_tier(
    target: &str,
    options: &RequestOptions,
    tier: FetchTier,
    rate_limiter: Option<&rustscrapling_fetch::HostRateController>,
) -> Result<(Value, DecodedContent, Vec<u8>), String> {
    options.output_controls.check_options(options.format)?;
    let lb = options.limitbreak.resolve()?;
    if options.timeout == 0 {
        return Err(error(
            "invalid_request",
            "timeout must be positive",
            "Set --timeout to a positive number",
        ));
    }
    // Upstream validates `init_script` while the config is built, so a bad path
    // fails before any browser starts.
    let init_script = browser_init_script(options)?;
    let tier_name = match tier {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    };
    crate::fetch_handler::run_with_fetch_handler(target, tier_name, options, || {
        execute_tier_inner(target, options, tier, rate_limiter, lb, init_script)
    })
}

fn execute_tier_inner(
    target: &str,
    options: &RequestOptions,
    tier: FetchTier,
    rate_limiter: Option<&rustscrapling_fetch::HostRateController>,
    lb: Option<std::sync::Arc<rustscrapling_fetch::LimitBreakRuntime>>,
    init_script: Option<rustscrapling_browser::InitScript>,
) -> Result<(Value, DecodedContent, Vec<u8>), String> {
    let total_started = Instant::now();
    let vault_auth = match options.vault_profile.as_deref() {
        Some(profile) => Some(crate::vault::resolve_profile_for_request(
            profile,
            options.vault_path.as_deref(),
            "GET",
            target,
            options.data.is_some(),
        )?),
        None => None,
    };
    let persona = resolve_persona(
        options,
        vault_auth.as_ref().and_then(|va| va.persona.as_deref()),
    )?;
    let fingerprint = resolve_fingerprint_with_persona(options, persona.as_ref().map(|(p, _)| p));
    if matches!(tier, FetchTier::Auto | FetchTier::Http)
        && crate::sources_media::is_youtube_target(target)
    {
        return fetch_youtube_media_fast_path(target, options);
    }
    let explicit_timezone = options.timezone.is_some() || persona.is_some();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| error("transport", &e.to_string(), "Check Tokio runtime"))?;
    let fetch_started = Instant::now();
    let (response, llms_source) = runtime
        .block_on(async {
            // `--timeout` is the budget of the whole command. The HTTP client only
            // bounds its own requests, while the browser tier navigates and waits
            // for challenge solvers on its own clocks, so the deadline is applied
            // here around every tier, the daemon round trip included.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(options.timeout);
            let ipc_tier = match tier {
                FetchTier::Auto => DaemonTier::Auto,
                FetchTier::Http => DaemonTier::Http,
                FetchTier::Browser => DaemonTier::Browser,
                FetchTier::Headed => DaemonTier::Headed,
            };
            let via_daemon = tokio::time::timeout_at(
                deadline,
                request_via_daemon(target, options, ipc_tier, lb.as_deref()),
            )
            .await
            .map_err(|_| over_budget(options))??;
            if let Some(result) = via_daemon {
                let actions = result
                    .actions
                    .into_iter()
                    .filter_map(|a| {
                        let kind = match a.kind.as_str() {
                            "consent" => rustscrapling_fetch::PerformedActionKind::Consent,
                            "expand" => rustscrapling_fetch::PerformedActionKind::Expand,
                            "scroll" => rustscrapling_fetch::PerformedActionKind::Scroll,
                            _ => return None,
                        };
                        Some(rustscrapling_fetch::PerformedAction {
                            kind,
                            target: a.target,
                        })
                    })
                    .collect();
                return Ok((
                    rustscrapling_fetch::FetchResponse::new(
                        result.status,
                        result.final_url,
                        result.headers,
                        result.body,
                        match result.tier {
                            DaemonTier::Auto => FetchTier::Auto,
                            DaemonTier::Http => FetchTier::Http,
                            DaemonTier::Browser => FetchTier::Browser,
                            DaemonTier::Headed => FetchTier::Headed,
                        },
                    )
                    .with_optional_protocol(result.protocol)
                    .with_actions(actions)
                    .with_fingerprint(Some(fingerprint.metadata())),
                    None,
                ));
            }
            let client = HttpClient::new(transport_options_with_persona(
                options,
                persona.as_ref().map(|(p, _)| p),
            ))
            .map_err(|e| error(e.kind.as_str(), &e.message, "Check network options"))?;
            if options.llms_txt {
                let llms_probe = tokio::time::timeout_at(
                    deadline,
                    rustscrapling_http::fetch_llms_txt(
                        &client,
                        target,
                        options.accept_language.as_deref(),
                    ),
                )
                .await
                .map_err(|_| over_budget(options))?;
                if let Some((resp, source)) = llms_probe {
                    return Ok((
                        rustscrapling_fetch::FetchResponse::from(resp)
                            .with_fingerprint(Some(fingerprint.metadata())),
                        Some(source),
                    ));
                }
            }
            let proxy_active = has_effective_proxy(options);
            let mut policy = FetchPolicy {
                timeout: Some(Duration::from_secs(options.timeout)),
                request_budget: Some(Duration::from_secs(options.timeout)),
                archive_fallback: options.archive_fallback,
                trust_warmup: options.warmup,
                ..FetchPolicy::default()
            };
            if tier == FetchTier::Auto {
                let total = Duration::from_secs(options.timeout);
                let margin = Duration::from_secs(3).min(total / 4);
                policy.http_tier_timeout = Some(auto_cli_http_tier_budget(total, proxy_active));
                policy.browser_timeout =
                    Some(total.saturating_sub(margin).max(Duration::from_secs(1)));
            }
            let mirror_router = resolve_mirror_router(options)?;
            let distill_store = resolve_distill_store(options);
            let adapter_store = resolve_adapter_store(options);
            let mut fetcher = Fetcher::new(client, policy).with_fingerprint(fingerprint.clone());
            if let Some(router) = &mirror_router {
                fetcher = fetcher.with_mirror_router(std::sync::Arc::clone(router));
            }
            if let Some(store) = &distill_store {
                fetcher = fetcher.with_distill_store(std::sync::Arc::clone(store));
            }
            if let Some(store) = &adapter_store {
                fetcher = fetcher.with_adapter_store(std::sync::Arc::clone(store));
            }
            if let Some(lb_runtime) = &lb {
                fetcher = fetcher.with_limitbreak(std::sync::Arc::clone(lb_runtime));
            }
            if let Some(rl) = rate_limiter {
                fetcher = fetcher.with_rate_limiter(rl.clone());
            }
            // Obscura is the default browser and Chrome the fallback; an explicit
            // engine flag pins the run to that engine alone.
            let effective_wait_selector = options.wait_selector.clone().or_else(|| {
                lb.as_deref()
                    .and_then(|runtime| runtime.match_playbook_url(target))
                    .and_then(|pb| pb.spec.wait_selector.clone())
            });
            let wait_policy = rustscrapling_browser::PageWait {
                network_idle: options.network_idle,
                wait_ms: options.wait,
                wait_selector: effective_wait_selector,
            };
            let chrome_no_sandbox =
                options.chrome_no_sandbox || rustscrapling_browser::chrome_no_sandbox_from_env();
            let pre_extract = rustscrapling_browser::PreExtractOptions {
                unfold: options.unfold,
                extract_charts: options.output_controls.charts,
                ..Default::default()
            };
            let effective_init_script =
                compose_browser_init_script(persona.as_ref().map(|(p, _)| p), init_script);
            let lane = BrowserLane::open_configured(crate::browser_adapter::BrowserLaneOptions {
                chrome_path: options.chrome_path.clone(),
                obscura_path: options.obscura_path.clone(),
                endpoint: options.cdp_url.clone(),
                proxy: options.proxy.clone(),
                init_script: effective_init_script,
                wait: wait_policy,
                chrome_no_sandbox,
                pre_extract,
                limitbreak: lb.clone(),
                fingerprint: browser_lane_fingerprint_with_persona(
                    options,
                    persona.is_some(),
                    &fingerprint,
                ),
                explicit_timezone,
            });
            if let Some(lane) = &lane {
                fetcher = fetcher.with_browser(lane.backend());
            }
            if let Some(auth_runtime) = crate::auth_cdp::runtime_for_url(
                target,
                options.chrome_path.clone(),
                chrome_no_sandbox,
                Duration::from_secs(options.timeout),
            ) {
                fetcher = fetcher.with_auth(auth_runtime);
            }
            let effective_tier = if options.unfold && tier == FetchTier::Auto {
                FetchTier::Browser
            } else {
                tier
            };
            let mut req = HttpRequest::get(target);
            if let Some((p, _)) = &persona {
                p.apply_to_http_request(&mut req);
            }
            if let Some(ref va) = vault_auth {
                req = va.apply_to_http_request(req);
            }
            if should_negotiate_markdown(options, effective_tier == FetchTier::Auto) {
                req = req.prefer_markdown();
            }
            let outcome =
                tokio::time::timeout_at(deadline, fetcher.fetch(req, effective_tier)).await;
            // Close the browsers before the runtime goes away, so their throwaway
            // profiles are deleted while the child handles are still valid. This
            // also runs after the deadline, so a timed-out browser is not leaked.
            if let Some(lane) = lane {
                lane.shutdown().await;
            }
            outcome
                .map_err(|_| over_budget(options))?
                .map(|resp| (resp, None))
                .map_err(|err| {
                    if let Some(ref va) = vault_auth {
                        if let Some(status @ (401 | 403)) = err.status {
                            return va.session_expired_error(status);
                        }
                        return va.redact_text(&fetch_error_with_proxy_context(err, proxy_active));
                    }
                    fetch_error_with_proxy_context(err, proxy_active)
                })
        })
        .map_err(|err| match &vault_auth {
            Some(va) => va.redact_text(&err),
            None => err,
        })?;
    let mut response = response;
    if let Some(ref va) = vault_auth {
        if matches!(response.status, 401 | 403) {
            return Err(va.session_expired_error(response.status));
        }
        va.redact_response_headers(&mut response.headers);
        va.redact_bytes(&mut response.body);
    }
    let fetch_ms = fetch_started.elapsed().as_millis() as u64;
    let extract_started = Instant::now();
    let decoded = validate_and_extract(ContentInput::from(&response), options.query.as_deref())
        .map_err(|err| match &vault_auth {
            Some(va) => va.redact_text(&err),
            None => err,
        })?;
    let extract_ms = extract_started.elapsed().as_millis() as u64;
    let attempt_meta = response.attempt_metadata;
    let fp_meta = response
        .fingerprint
        .unwrap_or_else(|| fingerprint.metadata());
    let proxy = rustscrapling_http::HttpResponse {
        status: response.status,
        final_url: response.final_url,
        headers: response.headers,
        body: response.body,
        http_version: response.protocol.unwrap_or_else(|| "CDP".into()),
        attempts: attempt_meta
            .total
            .max(response.attempts.len() as u32)
            .max(response.tier_attempts.len() as u32),
        http3_attempted: false,
        ip_family: None,
        ip_family_failed_over: false,
    };
    if matches!(tier, FetchTier::Auto | FetchTier::Http)
        && crate::sources_media::is_media_http_response(&proxy)
    {
        return upgrade_media_http_response(&proxy, options);
    }
    let mut document = response_document(
        &proxy,
        &decoded.source,
        decoded.extracted.as_ref(),
        decoded.binary.as_ref(),
    );
    let native_md_source =
        llms_source.or_else(|| rustscrapling_http::detect_native_markdown_source(&proxy));
    attach_native_markdown_metadata(&mut document, &decoded.source, native_md_source);
    attach_archive_metadata(&mut document, response.archive.as_ref());
    if let Some(warmup) = &response.warmup {
        document["warmup"] = json!(warmup);
    }
    attach_mirror_metadata(&mut document, response.mirror.as_ref());
    if attempt_meta.rate_limit_waits > 0 {
        document["rate_limit_waits"] = json!(attempt_meta.rate_limit_waits);
        document["rate_limit_wait_ms"] = json!(attempt_meta.rate_limit_wait_ms);
    }
    let mut warnings = response.warnings;
    for warning in &decoded.warnings {
        if !warnings.contains(warning) {
            warnings.push(warning.clone());
        }
    }
    document["tier"] = serde_json::to_value(response.tier).unwrap_or_else(|_| json!("unknown"));
    if !response.frames.is_empty() {
        document["frames"] = json!(response.frames);
    }
    if let Some(source) = response.source {
        document["source"] = serde_json::to_value(source).unwrap_or(Value::Null);
    }
    if let Some(degraded) = &response.degraded {
        document["degraded"] = json!(degraded);
    }
    if !response.tier_attempts.is_empty() {
        document["tier_attempts"] = json!(response.tier_attempts);
    }
    document["fingerprint"] = json!(fp_meta);
    document["limitbreak"] =
        crate::limitbreak::receipt_json(lb.as_deref(), &proxy.final_url, &decoded.source)?;
    if options.chrome_no_sandbox || rustscrapling_browser::chrome_no_sandbox_from_env() {
        let sandbox_warn = rustscrapling_browser::CHROME_SANDBOX_DISABLED_WARNING.to_owned();
        if !warnings.contains(&sandbox_warn) {
            warnings.push(sandbox_warn);
        }
    }
    if let Some((p, audit)) = &persona {
        document["persona"] = json!(p.metadata_from_audit(audit));
        for issue in &audit.issues {
            let msg = format!("persona_{}: {}", issue.code, issue.message);
            if !warnings.contains(&msg) {
                warnings.push(msg);
            }
        }
    }
    if !warnings.is_empty() {
        document["warnings"] = json!(warnings);
    }
    if !response.actions.is_empty() {
        document["actions"] = serde_json::to_value(&response.actions).unwrap_or_else(|_| json!([]));
    }
    if let Some(auth) = &response.auth {
        document["auth"] = json!(auth);
    }
    document["stages_ms"] = json!({
        "fetch_ms": fetch_ms,
        "extract_ms": extract_ms,
        "total_ms": total_started.elapsed().as_millis() as u64,
    });
    if let Some(ref va) = vault_auth {
        va.redact_json(&mut document);
        document["vault_auth"] = va.metadata_json();
    }
    Ok((document, decoded, proxy.body))
}

fn bound_document_if_requested(
    mut document: Value,
    max_chars: Option<usize>,
) -> Result<Value, String> {
    let Some(limit) = max_chars else {
        return Ok(document);
    };
    if document.to_string().chars().count() <= limit {
        return Ok(document);
    }
    let originals: Vec<String> = ["text", "markdown", "html"]
        .iter()
        .map(|field| {
            document
                .pointer(&format!("/content/{field}"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    let mut low = 0usize;
    let mut high = originals
        .iter()
        .map(|s| s.chars().count())
        .max()
        .unwrap_or(0);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let mut probe = document.clone();
        shrink_contents(&mut probe, &originals, mid);
        if probe.to_string().chars().count() <= limit {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    shrink_contents(&mut document, &originals, low);
    Ok(document)
}

/// Accept a local file (or stdin) without a network round-trip, while
/// keeping `md URL` on the exact same extraction and output contract.
pub fn run_markdown(target: &str, options: &RequestOptions) -> Result<(), String> {
    refuse_browser_only_options(options)?;
    options.output_controls.check_options(options.format)?;
    if target.starts_with("http://") || target.starts_with("https://") {
        return run_request_with_markdown_preference("GET", target, options, true);
    }
    let total_started = Instant::now();
    let lb = options.limitbreak.resolve()?;
    let raw = if target == "-" {
        use std::io::Read;
        let mut buf = Vec::new();
        std::io::stdin()
            .take(32 * 1024 * 1024)
            .read_to_end(&mut buf)
            .map_err(|e| error("io", &e.to_string(), "Provide UTF-8 HTML or PDF on stdin"))?;
        buf
    } else {
        std::fs::read(target).map_err(|e| error("io", &e.to_string(), "Check the source file"))?
    };
    let extract_started = Instant::now();
    let parsed = if is_pdf(None, &raw) {
        extract_pdf_page(
            &raw,
            PdfExtractOptions::default(),
            ExtractOptions {
                page_url: None,
                query: options.query.as_deref(),
                content_language: None,
            },
        )
        .map_err(pdf_cli_error)?
    } else {
        let hint = if target == "-" { "" } else { target };
        let (html, _) = rustscrapling_http::decode_body_owned(&[], raw.clone(), hint);
        extract(
            &html,
            ExtractOptions {
                page_url: None,
                query: options.query.as_deref(),
                content_language: None,
            },
        )
        .map_err(|msg| error("parse", &msg, "Inspect the input HTML"))?
    };
    let extract_ms = extract_started.elapsed().as_millis() as u64;
    let mut document = json!({
        "schema_version": 1,
        "url": target,
        "status": null,
        "tier": "local",
        "protocol": null,
        "limitbreak": crate::limitbreak::status_json(lb.as_deref()),
        "metadata": parsed.metadata,
        "extraction": parsed.stats,
        "headings": parsed.headings,
        "paragraphs": parsed.paragraphs,
        "content": {"html":parsed.html,"text":parsed.text,"markdown":parsed.markdown},
        "truncated": false,
        "stages_ms": {
            "fetch_ms": 0,
            "extract_ms": extract_ms,
            "total_ms": total_started.elapsed().as_millis() as u64,
        },
    });
    if options.output_controls.tables {
        inject_extracted_tables(&mut document, &raw, None)?;
    }
    if options.output_controls.charts {
        inject_extracted_charts(&mut document, &raw)?;
    }
    emit_output(document, options, Some(&parsed), None)
}
