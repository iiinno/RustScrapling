//! Request, tiered-fetch, and local/remote markdown execution pipelines.

use std::time::{Duration, Instant};

use rustscrapling_daemon::FetchTier as DaemonTier;
use rustscrapling_extract::{extract, extract_pdf_page, is_pdf, ExtractOptions, PdfExtractOptions};
use rustscrapling_fetch::{
    content_defect, effective_text_score, useful_text_threshold, ContentInput, DecodedContent,
    DegradedInfo, FetchErrorKind, FetchOptions as FetchPolicy, FetchResponse, FetchTier, Fetcher,
    TierAttemptTrace,
};
use rustscrapling_http::{CoherentFingerprintProfile, HttpClient, HttpRequest, SessionHandoffJar};
use serde_json::{json, Value};

use crate::browser_adapter::BrowserLane;
use crate::domain_ledger::{
    global_ledger, now_unix_secs, BackendObservation, BackendSelection, DomainLedger, FetchBackend,
    GraduationStage, OutcomeKind, RenderingPrediction, RenderingType,
};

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
        inject_extracted_tables(&mut document, &body, None, Some(&decoded.source))?;
    }
    if options.output_controls.charts && decoded.binary.is_none() {
        inject_extracted_charts(&mut document, &body, Some(&decoded.source))?;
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
        inject_extracted_tables(&mut document, &body, None, Some(&decoded.source))?;
    }
    if options.output_controls.charts && decoded.binary.is_none() {
        inject_extracted_charts(&mut document, &body, Some(&decoded.source))?;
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
                let mut client = HttpClient::new(transport_options_with_persona(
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
                if handoff_jar_eligible(options, vault_auth.is_some()) {
                    client = client.with_handoff_jar(global_handoff_jar().clone());
                }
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
    .map_err(|err| {
        let enriched = enrich_error_with_hitl_hint(
            err,
            response.status,
            &response.headers,
            &response.body,
            &response.final_url,
        );
        match &vault_auth {
            Some(va) => va.redact_text(&enriched),
            None => enriched,
        }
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
        inject_extracted_tables(&mut document, &body, None, Some(&decoded.source))?;
    }
    if options.output_controls.charts && decoded.binary.is_none() {
        inject_extracted_charts(&mut document, &body, Some(&decoded.source))?;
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
        inject_extracted_tables(&mut document, &body, None, Some(&decoded.source))?;
    }
    if options.output_controls.charts && decoded.binary.is_none() {
        inject_extracted_charts(&mut document, &body, Some(&decoded.source))?;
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

/// Fast-path escalation decision for `FetchTier::Auto` HTTP responses (#386).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoHttpEscalation {
    /// Clean HTTP response (or definitive non-block non-2xx like 404/410) —
    /// return immediately on the HTTP tier without probing or initializing any
    /// browser lane.
    StayHttp,
    /// Concrete bot-wall, WAF challenge, empty body, decode error, client
    /// redirect, or thin JavaScript shell — escalate to the browser tier.
    EscalateBrowser(&'static str),
}

/// Fast visible-text threshold above which an HTML body is accepted directly on
/// the HTTP tier without running a secondary DOM extraction pass (#386).
const AUTO_FAST_ACCEPT_VISIBLE_CHARS: usize = 1_200;

#[inline]
fn starts_with_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    haystack.len() >= needle_lower.len()
        && haystack[..needle_lower.len()].eq_ignore_ascii_case(needle_lower)
}

#[inline]
fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if haystack.len() < nlen {
        return false;
    }
    let first_lo = needle_lower[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let end = haystack.len() - nlen + 1;
    let mut i = 0usize;
    if first_lo == first_hi {
        while i < end {
            let Some(rel) = haystack[i..end].iter().position(|&b| b == first_lo) else {
                return false;
            };
            let pos = i + rel;
            if haystack[pos..pos + nlen].eq_ignore_ascii_case(needle_lower) {
                return true;
            }
            i = pos + 1;
        }
    } else {
        while i < end {
            let Some(rel) = haystack[i..end]
                .iter()
                .position(|&b| b == first_lo || b == first_hi)
            else {
                return false;
            };
            let pos = i + rel;
            if haystack[pos..pos + nlen].eq_ignore_ascii_case(needle_lower) {
                return true;
            }
            i = pos + 1;
        }
    }
    false
}

fn body_looks_html(body: &[u8]) -> bool {
    let bytes = &body[..body.len().min(65_536)];
    let mut saw_div_open = false;
    let mut saw_div_close = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        let pos = i + rel;
        let rest = &bytes[pos..];
        if starts_with_ascii_ci(rest, b"<html")
            || starts_with_ascii_ci(rest, b"<!doctype")
            || starts_with_ascii_ci(rest, b"<body")
        {
            return true;
        }
        if !saw_div_open && starts_with_ascii_ci(rest, b"<div") {
            saw_div_open = true;
            if saw_div_close {
                return true;
            }
        } else if !saw_div_close && starts_with_ascii_ci(rest, b"</div") {
            saw_div_close = true;
            if saw_div_open {
                return true;
            }
        }
        i = pos + 1;
    }
    false
}

fn body_has_meta_refresh(body: &[u8]) -> bool {
    let head = &body[..body.len().min(8_192)];
    with_lowercased_prefix(head, |head_lc| {
        head_lc.contains("http-equiv") && head_lc.contains("refresh")
    })
}

fn body_mentions_frameset(body: &[u8]) -> bool {
    let head = &body[..body.len().min(32_768)];
    let mut i = 0usize;
    while i < head.len() {
        let Some(rel) = head[i..].iter().position(|&b| b == b'<') else {
            return false;
        };
        let pos = i + rel;
        if starts_with_ascii_ci(&head[pos..], b"<frameset") {
            return true;
        }
        i = pos + 1;
    }
    false
}

#[inline]
fn count_visible_bytes(slice: &[u8]) -> usize {
    if slice.is_ascii() {
        slice.iter().filter(|&&b| !b.is_ascii_whitespace()).count()
    } else {
        let text = String::from_utf8_lossy(slice);
        text.chars()
            .filter(|&ch| {
                !ch.is_whitespace()
                    && !matches!(
                        ch,
                        '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}' | '\u{180e}'
                    )
            })
            .count()
    }
}

fn fast_html_visible_chars(body: &[u8]) -> usize {
    let mut count = 0usize;
    let mut skipping: u8 = 0; // 0 = text, 1 = tag, 2 = script, 3 = style
    let mut i = 0usize;
    while i < body.len() {
        match skipping {
            0 => {
                // Jump straight to the next '<' byte instead of checking every byte.
                let next_lt = body[i..]
                    .iter()
                    .position(|&b| b == b'<')
                    .map_or(body.len(), |rel| i + rel);
                if next_lt > i {
                    count += count_visible_bytes(&body[i..next_lt]);
                    if count >= AUTO_FAST_ACCEPT_VISIBLE_CHARS {
                        return count;
                    }
                }
                if next_lt == body.len() {
                    break;
                }
                let rest = &body[next_lt..];
                if starts_with_ascii_ci(rest, b"<script") {
                    skipping = 2;
                    i = next_lt + 7;
                } else if starts_with_ascii_ci(rest, b"<style") {
                    skipping = 3;
                    i = next_lt + 6;
                } else {
                    skipping = 1;
                    i = next_lt + 1;
                }
            }
            1 => {
                // Inside a tag: jump straight to '>'.
                let Some(rel) = body[i..].iter().position(|&b| b == b'>') else {
                    break;
                };
                skipping = 0;
                i += rel + 1;
            }
            2 => {
                // Inside <script>: jump directly between '<' bytes until </script.
                let Some(rel) = body[i..].iter().position(|&b| b == b'<') else {
                    break;
                };
                let pos = i + rel;
                if starts_with_ascii_ci(&body[pos..], b"</script") {
                    // Advance past closing '>' if present (matches original tag-skip behavior).
                    skipping = 1;
                    i = pos + 8;
                } else {
                    i = pos + 1;
                }
            }
            _ => {
                // Inside <style>: jump directly between '<' bytes until </style.
                let Some(rel) = body[i..].iter().position(|&b| b == b'<') else {
                    break;
                };
                let pos = i + rel;
                if starts_with_ascii_ci(&body[pos..], b"</style") {
                    skipping = 1;
                    i = pos + 7;
                } else {
                    i = pos + 1;
                }
            }
        }
    }
    count
}

fn html_has_executable_script_bytes(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            return false;
        };
        let pos = i + rel;
        if starts_with_ascii_ci(&bytes[pos..], b"<script") {
            let after = &bytes[pos + 7..];
            let end = after.iter().position(|&b| b == b'>').unwrap_or(after.len());
            let attrs = &after[..end];
            let is_non_exec = contains_ascii_ci(attrs, b"application/ld+json")
                || contains_ascii_ci(attrs, b"application/json")
                || contains_ascii_ci(attrs, b"text/template")
                || contains_ascii_ci(attrs, b"text/html")
                || contains_ascii_ci(attrs, b"importmap");
            if !is_non_exec {
                return true;
            }
            i = pos + 7 + end;
        } else {
            i = pos + 1;
        }
    }
    false
}

fn html_has_executable_script(source: &str) -> bool {
    html_has_executable_script_bytes(source.as_bytes())
}

fn has_nonempty_header(headers: &[(String, String)], name: &str) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case(name) && !v.trim().is_empty())
}

fn has_header_prefix(headers: &[(String, String)], prefix: &str) -> bool {
    let prefix_bytes = prefix.as_bytes();
    headers.iter().any(|(k, v)| {
        k.len() >= prefix_bytes.len()
            && k.as_bytes()[..prefix_bytes.len()].eq_ignore_ascii_case(prefix_bytes)
            && !v.trim().is_empty()
    })
}

fn has_header_containing(headers: &[(String, String)], name: &str, needle_lower: &str) -> bool {
    let needle = needle_lower.as_bytes();
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case(name) && contains_ascii_ci(v.as_bytes(), needle))
}

fn is_root_path_url(raw_url: &str) -> bool {
    let bytes = raw_url.as_bytes();
    let after_scheme = if starts_with_ascii_ci(bytes, b"https://") {
        &bytes[8..]
    } else if starts_with_ascii_ci(bytes, b"http://") {
        &bytes[7..]
    } else {
        return url::Url::parse(raw_url)
            .map(|u| {
                let p = u.path();
                p.is_empty() || p == "/"
            })
            .unwrap_or(false);
    };
    if after_scheme.is_empty() {
        return false;
    }
    match after_scheme
        .iter()
        .position(|&b| b == b'/' || b == b'?' || b == b'#')
    {
        None => true,
        Some(pos) => {
            if after_scheme[pos] != b'/' {
                return true;
            }
            let rest = &after_scheme[pos + 1..];
            rest.is_empty() || rest[0] == b'?' || rest[0] == b'#'
        }
    }
}

/// Lowercases an up-to-32KB prefix on the stack (zero heap allocation for valid UTF-8)
/// so callers can use stdlib's SIMD-accelerated `str::contains` (Two-Way / memchr).
#[inline]
fn with_lowercased_prefix<R>(body_prefix: &[u8], f: impl FnOnce(&str) -> R) -> R {
    let n = body_prefix.len();
    if n <= 4_096 {
        let mut buf = [0u8; 4_096];
        buf[..n].copy_from_slice(body_prefix);
        buf[..n].make_ascii_lowercase();
        if let Ok(s) = std::str::from_utf8(&buf[..n]) {
            return f(s);
        }
    } else if n <= 32 * 1024 {
        let mut buf = [0u8; 32 * 1024];
        buf[..n].copy_from_slice(body_prefix);
        buf[..n].make_ascii_lowercase();
        if let Ok(s) = std::str::from_utf8(&buf[..n]) {
            return f(s);
        }
    }
    let owned = String::from_utf8_lossy(body_prefix).to_ascii_lowercase();
    f(&owned)
}

/// Grouped SIMD-friendly `str::contains` scanner for standalone WAF / bot-wall markers
/// in an already-lowercased 32KB prefix of an HTTP response body (200/403/404/429/503).
fn body_has_waf_bot_marker_lc(body_lc: &str, body_len: usize, is_akamai_header: bool) -> bool {
    if body_lc.contains("cf-")
        && (body_lc.contains("cf-chl-widget")
            || body_lc.contains("cf-browser-verification")
            || body_lc.contains("cf-chl-bypass")
            || body_lc.contains("cf-turnstile"))
    {
        return true;
    }
    if body_lc.contains("captcha")
        && (body_lc.contains("complete the captcha")
            || body_lc.contains("captcha-delivery.com")
            || body_lc.contains("px-captcha")
            || body_lc.contains("datadome.co/captcha")
            || body_lc.contains("automated queries"))
    {
        return true;
    }
    if body_lc.contains("vercel")
        && (body_lc.contains("_vercel/security")
            || body_lc.contains("vercel security checkpoint")
            || body_lc.contains("vercel-challenge")
            || body_lc.contains("failed to verify your browser"))
    {
        return true;
    }
    if body_lc.contains("access denied")
        && body_lc.contains("reference #")
        && (is_akamai_header
            || body_len < 16_384
            || body_lc.contains("edgesuite")
            || body_lc.contains("permission to access")
            || body_lc.contains("<title>access denied"))
    {
        return true;
    }
    if body_lc.contains("perimeterx")
        && (body_lc.contains("captcha")
            || body_lc.contains("blocked")
            || body_lc.contains("verify")
            || body_lc.contains("challenge")
            || body_lc.contains("_pxappid"))
    {
        return true;
    }
    if body_lc.contains("datadome")
        && (body_lc.contains("dd.js")
            || body_lc.contains("captcha-delivery")
            || body_lc.contains("blocked")
            || body_lc.contains("interstitial"))
    {
        return true;
    }
    if (body_lc.contains("antibot") || body_lc.contains("anti-bot"))
        && (body_lc.contains("challenge")
            || body_lc.contains("verify")
            || body_lc.contains("checking")
            || body_lc.contains("blocked")
            || body_lc.contains("protection")
            || body_lc.contains("captcha")
            || body_lc.contains("enable javascript"))
    {
        return true;
    }
    if body_lc.contains("bot protection")
        && (body_lc.contains("verify")
            || body_lc.contains("challenge")
            || body_lc.contains("blocked")
            || body_lc.contains("checking")
            || body_lc.contains("security"))
    {
        return true;
    }
    if body_lc.contains("incapsula")
        && (body_lc.contains("_incapsula_resource") || body_lc.contains("incapsula incident id"))
    {
        return true;
    }
    if body_lc.contains("ddos")
        && (body_lc.contains("ddos-guard") || body_lc.contains("ddos protection by"))
    {
        return true;
    }
    if body_lc.contains("anubis")
        && (body_lc.contains("anubis_challenge") || body_lc.contains("techaro.lol/anubis"))
    {
        return true;
    }
    if body_lc.contains("your browser")
        && (body_lc.contains("checking your browser before accessing")
            || body_lc.contains("we're verifying your browser")
            || body_lc.contains("we\u{2019}re verifying your browser")
            || body_lc.contains("failed to verify your browser"))
    {
        return true;
    }
    if (body_lc.contains("you are human") || body_lc.contains("you are a human"))
        && (body_lc.contains("verify you are human")
            || body_lc.contains("verifying you are human")
            || body_lc.contains("please verify you are a human")
            || body_lc.contains("confirm you are human")
            || body_lc.contains("confirm you are a human"))
    {
        return true;
    }
    if body_lc.contains("not a bot")
        && (body_lc.contains("making sure you're not a bot")
            || body_lc.contains("making sure you\u{2019}re not a bot")
            || body_lc.contains("press & hold")
            || body_lc.contains("press and hold"))
    {
        return true;
    }
    if body_lc.contains("cloudflare")
        && (body_lc.contains("attention required! | cloudflare")
            || body_lc.contains("sorry, you have been blocked"))
    {
        return true;
    }
    if body_lc.contains("awswaf")
        && (body_lc.contains("challenge.js") || body_lc.contains("gokuprops"))
    {
        return true;
    }
    (body_lc.contains("/cdn-cgi/challenge-platform/")
        && (body_lc.contains("orchestrate/") || body_lc.contains("chl_page")))
        || body_lc.contains("cf_chl_opt")
        || body_lc.contains("bot verification required")
        || body_lc.contains("enable javascript and cookies to continue")
        || body_lc.contains("proof-of-work challenge")
        || body_lc.contains("pardon our interruption")
        || body_lc.contains("errors.edgesuite.net")
        || body_lc.contains("_pxappid")
        || body_lc.contains("unusual traffic from your computer network")
        || (body_lc.contains("just a moment...")
            && (body_lc.contains("<title>") || body_lc.contains("<html")))
}

/// Check explicit WAF/bot-mitigation response headers.
///
/// Always-mitigation headers trigger on any status (including 200 OK);
/// vendor presence headers like `x-datadome` or generic `x-px-*` only trigger
/// on non-2xx block/challenge statuses (`403`, `404`, `429`, `503`) so clean
/// 200 OK pages behind DataDome/PerimeterX stay fast on HTTP.
fn has_waf_mitigation_headers(status: u16, headers: &[(String, String)]) -> bool {
    if has_nonempty_header(headers, "cf-mitigated")
        || has_nonempty_header(headers, "x-vercel-mitigated")
        || has_nonempty_header(headers, "x-vercel-challenge-token")
        || has_nonempty_header(headers, "x-dd-b")
        || has_nonempty_header(headers, "x-dd-type")
        || has_nonempty_header(headers, "x-px-block")
        || has_nonempty_header(headers, "x-amzn-waf-action")
        || has_nonempty_header(headers, "x-sucuri-block")
    {
        return true;
    }
    if matches!(status, 403 | 404 | 429 | 503)
        && (has_nonempty_header(headers, "x-datadome") || has_header_prefix(headers, "x-px-"))
    {
        return true;
    }
    false
}

/// Detect whether any HTTP 200/403/404/429/503 response carries concrete WAF or
/// bot-wall challenge markers (Cloudflare, Vercel Security Checkpoint, Akamai
/// Access Denied/Reference #, Antibot, DataDome, PerimeterX, AWS WAF, Incapsula).
pub(crate) fn has_waf_or_bot_wall_markers(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    final_url: &str,
) -> bool {
    if !matches!(status, 200 | 403 | 404 | 429 | 503) {
        return false;
    }
    if status == 404 {
        return is_soft_404_bot_wall(headers, body, final_url);
    }
    if has_waf_mitigation_headers(status, headers) {
        return true;
    }
    let is_akamai = has_nonempty_header(headers, "akamai-grn")
        || has_nonempty_header(headers, "x-akamai-transformed")
        || has_header_containing(headers, "server", "akamai");
    let body_prefix = &body[..body.len().min(32 * 1024)];
    with_lowercased_prefix(body_prefix, |body_lc| {
        if body_has_waf_bot_marker_lc(body_lc, body.len(), is_akamai) {
            return true;
        }
        let is_cloudflare = has_nonempty_header(headers, "cf-ray")
            || has_header_containing(headers, "server", "cloudflare");
        if is_cloudflare
            && (body_lc.contains("just a moment")
                || body_lc.contains("checking your browser")
                || body_lc.contains("attention required")
                || body_lc.contains("cf-error")
                || body_lc.contains("cf-chl")
                || (status != 200
                    && (body_lc.contains("turnstile") || body_lc.contains("enable javascript"))))
        {
            return true;
        }
        let is_vercel = has_nonempty_header(headers, "x-vercel-id")
            || has_nonempty_header(headers, "x-vercel-error")
            || has_header_containing(headers, "server", "vercel");
        if is_vercel
            && (has_header_containing(headers, "x-vercel-error", "mitigated")
                || has_header_containing(headers, "x-vercel-error", "challenge")
                || has_header_containing(headers, "x-vercel-error", "blocked")
                || body_lc.contains("security checkpoint")
                || body_lc.contains("verifying your browser")
                || body_lc.contains("checking your browser")
                || body_lc.contains("bot protection")
                || body_lc.contains("js challenge"))
        {
            return true;
        }
        let is_aws_cf = has_nonempty_header(headers, "x-amz-cf-id")
            || has_nonempty_header(headers, "x-amzn-requestid");
        is_aws_cf
            && (body_lc.contains("awswaf")
                || body_lc.contains("challenge.js")
                || body_lc.contains("gokuprops")
                || body_lc.contains("human verification"))
    })
}

/// Detect whether an HTTP 404 response is actually a CDN/WAF soft-404 bot wall
/// or JS challenge interstitial (Issue #377), rather than a genuine 404 page.
///
/// Genuine 404 pages (even behind Cloudflare/Vercel/Fastly/Akamai) MUST return
/// `false` so they remain terminal on the HTTP tier with zero browser overhead.
pub(crate) fn is_soft_404_bot_wall(
    headers: &[(String, String)],
    body: &[u8],
    final_url: &str,
) -> bool {
    // 1. Explicit WAF / bot-mitigation response headers.
    if has_waf_mitigation_headers(404, headers) {
        return true;
    }

    let is_akamai = has_nonempty_header(headers, "akamai-grn")
        || has_nonempty_header(headers, "x-akamai-transformed")
        || has_header_containing(headers, "server", "akamai");
    let body_prefix = &body[..body.len().min(32 * 1024)];

    with_lowercased_prefix(body_prefix, |body_lc| {
        // 2. Concrete standalone WAF / bot-wall / JS-challenge body markers.
        if body_has_waf_bot_marker_lc(body_lc, body.len(), is_akamai) {
            return true;
        }

        // 3. CDN header + challenge/JS-check body combinations (CDN header alone is NOT sufficient).
        let is_cloudflare = has_nonempty_header(headers, "cf-ray")
            || has_header_containing(headers, "server", "cloudflare");
        if is_cloudflare
            && (body_lc.contains("just a moment")
                || body_lc.contains("checking your browser")
                || body_lc.contains("attention required")
                || body_lc.contains("cf-error")
                || body_lc.contains("cf-chl")
                || body_lc.contains("enable javascript")
                || body_lc.contains("turnstile")
                || body_lc.contains("security check"))
        {
            return true;
        }

        let is_vercel = has_nonempty_header(headers, "x-vercel-id")
            || has_nonempty_header(headers, "x-vercel-error")
            || has_header_containing(headers, "server", "vercel");
        if is_vercel
            && (has_header_containing(headers, "x-vercel-error", "mitigated")
                || has_header_containing(headers, "x-vercel-error", "challenge")
                || has_header_containing(headers, "x-vercel-error", "blocked")
                || body_lc.contains("security checkpoint")
                || body_lc.contains("verifying your browser")
                || body_lc.contains("checking your browser")
                || body_lc.contains("bot protection")
                || body_lc.contains("js challenge"))
        {
            return true;
        }

        let is_aws_cf = has_nonempty_header(headers, "x-amz-cf-id")
            || has_nonempty_header(headers, "x-amzn-requestid");
        if is_aws_cf
            && (body_lc.contains("awswaf")
                || body_lc.contains("challenge.js")
                || body_lc.contains("gokuprops")
                || body_lc.contains("human verification"))
        {
            return true;
        }

        if is_akamai && body_lc.contains("access denied") && body_lc.contains("reference #") {
            return true;
        }

        // 4. Root-path CDN soft-404 with empty body, meta-refresh, or JS-only interstitial
        //    (e.g. fingerprint-gated 404 on https://react.dev/ while real 404s carry "404"/"not found").
        let has_cdn_edge = is_cloudflare
            || is_vercel
            || is_aws_cf
            || is_akamai
            || has_nonempty_header(headers, "x-fastly-request-id")
            || has_header_containing(headers, "server", "fastly");
        if has_cdn_edge && is_root_path_url(final_url) {
            let trimmed_empty = body.iter().all(|b| b.is_ascii_whitespace());
            if trimmed_empty {
                return true;
            }
            let head_lc = &body_lc[..body_lc.len().min(8_192)];
            if head_lc.contains("http-equiv") && head_lc.contains("refresh") {
                return true;
            }
            let looks_genuine_404 = body_lc.contains("not found") || body_lc.contains("404");
            if !looks_genuine_404
                && body_looks_html(body)
                && fast_html_visible_chars(body) < 80
                && html_has_executable_script_bytes(body_prefix)
            {
                return true;
            }
        }

        false
    })
}

/// Classify whether a `FetchTier::Auto` HTTP response can return immediately on
/// the HTTP tier or must escalate to a browser (#386, #377, L5-07).
///
/// Guarantees zero bot-wall leakage: any HTTP 200/403/404/429/503 response with
/// WAF or challenge markers (Cloudflare, Vercel Security Checkpoint, Akamai
/// Access Denied/Reference #, Antibot, DataDome, PerimeterX, thin JS-only SPA
/// shell) escalates cleanly to the browser tier.
pub(crate) fn classify_auto_http_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    final_url: &str,
) -> AutoHttpEscalation {
    // 1. Fast zero-alloc WAF / bot-wall check on 404 before scanning full bodies.
    if status == 404 {
        if is_soft_404_bot_wall(headers, body, final_url)
            || rustscrapling_fetch::classify_waf(status, headers, body).is_some()
        {
            return AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall");
        }
        return AutoHttpEscalation::StayHttp;
    }

    // 2. Zero-bot-wall guarantee on 200/403/429/503 BEFORE any fast-accept or
    //    non-2xx short-circuit (closes 200-OK verbose bot-walls, 429 rate-limit
    //    challenges, and 503 WAF interstitials).
    if matches!(status, 200 | 403 | 429 | 503)
        && has_waf_or_bot_wall_markers(status, headers, body, final_url)
    {
        return AutoHttpEscalation::EscalateBrowser(FetchErrorKind::Blocked.as_str());
    }

    if let Some(err) = content_defect(status, headers, body, FetchTier::Http, final_url) {
        if !(200..300).contains(&status) && err.kind != FetchErrorKind::Blocked {
            return AutoHttpEscalation::StayHttp;
        }
        return AutoHttpEscalation::EscalateBrowser(err.kind.as_str());
    }
    if !(200..300).contains(&status) {
        return AutoHttpEscalation::StayHttp;
    }
    if !body_looks_html(body) {
        return AutoHttpEscalation::StayHttp;
    }
    if body_has_meta_refresh(body) {
        return AutoHttpEscalation::EscalateBrowser("client_redirect");
    }
    let visible = fast_html_visible_chars(body);
    if visible >= AUTO_FAST_ACCEPT_VISIBLE_CHARS {
        return AutoHttpEscalation::StayHttp;
    }
    let decoded = ContentInput::new(status, headers, body, FetchTier::Http, final_url)
        .decode_source()
        .ok();
    let source = decoded
        .as_deref()
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| String::from_utf8_lossy(body));
    // Short-circuit before expensive full HTML5 DOM extraction when no executable <script> exists.
    if !html_has_executable_script(&source) {
        return AutoHttpEscalation::StayHttp;
    }
    let (score, threshold) = extract(&source, ExtractOptions::default())
        .map(|page| {
            let weighted = effective_text_score(&page.markdown);
            let score = weighted.max(page.stats.page_chars);
            let threshold = useful_text_threshold(&page.markdown);
            (score, threshold)
        })
        .unwrap_or((visible, 120));
    if score < threshold {
        AutoHttpEscalation::EscalateBrowser("js_shell")
    } else {
        AutoHttpEscalation::StayHttp
    }
}

/// The HTTP fast path's outcome as an entry of a failure's `attempts`. The
/// fetcher only saw the browser tier, so it cannot list this one itself.
fn http_tier_attempt(trace: TierAttemptTrace) -> rustscrapling_fetch::TierAttempt {
    rustscrapling_fetch::TierAttempt {
        tier: "http".to_owned(),
        ms: trace.elapsed_ms,
        kind: trace.outcome,
    }
}

/// Post-escalation bot-wall verification for browser responses so a failed
/// Native Chrome attempt triggers Obscura fallback rather than leaking a
/// challenge page or poisoning the domain ledger.
pub(crate) fn is_post_escalation_bot_wall(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    final_url: &str,
) -> bool {
    if has_waf_or_bot_wall_markers(status, headers, body, final_url) {
        return true;
    }
    content_defect(status, headers, body, FetchTier::Browser, final_url)
        .is_some_and(|err| err.kind == FetchErrorKind::Blocked)
}

/// Return the static slice of candidate backends permitted by `tier` and explicit
/// CLI engine pins (`--chrome-path`, `--obscura-path`).
pub(crate) fn available_backends_for_options(
    tier: FetchTier,
    options: &RequestOptions,
) -> &'static [FetchBackend] {
    const ONLY_HTTP: &[FetchBackend] = &[FetchBackend::Http];
    const ONLY_CHROME: &[FetchBackend] = &[FetchBackend::NativeChrome];
    const ONLY_OBSCURA: &[FetchBackend] = &[FetchBackend::Obscura];
    const BROWSER_BOTH: &[FetchBackend] = &[FetchBackend::NativeChrome, FetchBackend::Obscura];
    const AUTO_PINNED_CHROME: &[FetchBackend] = &[
        FetchBackend::Http,
        FetchBackend::Tier15Ssr,
        FetchBackend::NativeChrome,
    ];
    const AUTO_PINNED_OBSCURA: &[FetchBackend] = &[
        FetchBackend::Http,
        FetchBackend::Tier15Ssr,
        FetchBackend::Obscura,
    ];

    match tier {
        FetchTier::Http => ONLY_HTTP,
        FetchTier::Auto => {
            if options.obscura_path.is_some() {
                AUTO_PINNED_OBSCURA
            } else if options.chrome_path.is_some() {
                AUTO_PINNED_CHROME
            } else {
                &FetchBackend::ALL
            }
        }
        FetchTier::Browser | FetchTier::Headed => {
            if options.obscura_path.is_some() {
                ONLY_OBSCURA
            } else if options.chrome_path.is_some() {
                ONLY_CHROME
            } else {
                BROWSER_BOTH
            }
        }
    }
}

/// Deterministic fetch-planning hook backed by a provided [`DomainLedger`].
#[allow(dead_code)]
pub(crate) fn plan_backend_selection_with_ledger(
    ledger: &DomainLedger,
    target: &str,
    options: &RequestOptions,
    tier: FetchTier,
    now_secs: u64,
) -> BackendSelection {
    let available = available_backends_for_options(tier, options);
    ledger.choose_optimal_backend(target, available, now_secs)
}

/// Deterministic combined backend + `(host, first_path_segment)` rendering prediction hook.
pub(crate) fn plan_backend_and_prediction_with_ledger(
    ledger: &DomainLedger,
    target: &str,
    options: &RequestOptions,
    tier: FetchTier,
    now_secs: u64,
) -> (BackendSelection, Option<RenderingPrediction>) {
    let available = available_backends_for_options(tier, options);
    (
        ledger.choose_optimal_backend(target, available, now_secs),
        ledger.predict_rendering_type(target, now_secs),
    )
}

/// Hot-path fetch-planning hook reading the process-wide in-memory [`DomainLedger`]
/// and [`crate::domain_ledger::RenderingTypePredictor`] in a single read lock.
#[inline]
fn plan_backend_and_prediction(
    target: &str,
    options: &RequestOptions,
    tier: FetchTier,
    now_secs: u64,
) -> (BackendSelection, Option<RenderingPrediction>) {
    if let Ok(guard) = global_ledger().read() {
        plan_backend_and_prediction_with_ledger(&guard, target, options, tier, now_secs)
    } else {
        let empty = DomainLedger::default();
        plan_backend_and_prediction_with_ledger(&empty, target, options, tier, now_secs)
    }
}

#[inline]
fn record_global_observation(target: &str, obs: BackendObservation) {
    if let Ok(mut guard) = global_ledger().write() {
        let _ = guard.record_observation(target, obs);
    }
}

#[inline]
fn classify_escalation_outcome(reason: &str) -> OutcomeKind {
    match reason {
        "soft_404_bot_wall" | "blocked" => OutcomeKind::BotWallOrSoft404,
        "js_shell" | "empty" | "client_redirect" => OutcomeKind::ThinContent,
        _ => OutcomeKind::TransportError,
    }
}

/// Load the user's persisted `0600` [`SessionHandoffJar`] from `path` when
/// present and valid, falling back to an empty in-memory jar otherwise.
pub(crate) fn load_persisted_handoff_jar(path: Option<&std::path::Path>) -> SessionHandoffJar {
    let Some(p) = path else {
        return SessionHandoffJar::default();
    };
    if std::fs::symlink_metadata(p).is_err() {
        return SessionHandoffJar::default();
    }
    SessionHandoffJar::load_from_path(p).unwrap_or_default()
}

/// Process-wide bounded session handoff jar (`256` origins, `64` cookies/origin,
/// `1800s` TTL) initialized from the user's persisted `0600` handoff jar (when
/// present) and shared across `auto --stdin` batch URLs and sequential requests
/// so authorized / clearance cookies are automatically replayed on Tier 1 HTTP.
static GLOBAL_HANDOFF_JAR: std::sync::OnceLock<SessionHandoffJar> = std::sync::OnceLock::new();

#[inline]
pub(crate) fn global_handoff_jar() -> &'static SessionHandoffJar {
    GLOBAL_HANDOFF_JAR.get_or_init(|| {
        let path = crate::auth::default_handoff_jar_path();
        load_persisted_handoff_jar(path.as_deref())
    })
}

/// When an HTTP or browser response triggers a [`rustscrapling_fetch::ChallengeDiagnostic`]
/// with `hitl_actionable == true`, return the diagnostic and an actionable CLI
/// recovery hint pointing directly to `rscr auth handoff <url>` (Issue #464).
pub(crate) fn hitl_handoff_hint_for_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> Option<(rustscrapling_fetch::ChallengeDiagnostic, String)> {
    let diag = rustscrapling_fetch::classify_challenge_with_url(status, headers, body, url)?;
    if !diag.hitl_actionable {
        return None;
    }
    let hint = format!(
        "{} Run `rscr auth handoff {url}` to sign in or verify in your headed browser and reuse the authorized session.",
        diag.hitl_hint
    );
    Some((diag, hint))
}

/// Enrich a serialized CLI error JSON payload with an actionable `rscr auth handoff <url>`
/// hint whenever the response triggers `ChallengeDiagnostic.hitl_actionable == true`.
pub(crate) fn enrich_error_with_hitl_hint(
    err_json: String,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> String {
    let Some((diag, hitl_hint)) = hitl_handoff_hint_for_response(status, headers, body, url) else {
        return err_json;
    };
    if let Ok(mut parsed) = serde_json::from_str::<Value>(&err_json) {
        if let Some(err_obj) = parsed.get_mut("error").and_then(Value::as_object_mut) {
            err_obj.insert("hint".to_owned(), Value::String(hitl_hint));
            err_obj.insert(
                "challenge".to_owned(),
                json!({
                    "kind": diag.kind.as_str(),
                    "hitl_actionable": true,
                    "hitl_command": format!("rscr auth handoff {url}"),
                }),
            );
            return parsed.to_string();
        }
    }
    format!("{err_json} ({hitl_hint})")
}

#[inline]
pub(crate) fn handoff_jar_eligible(options: &RequestOptions, has_vault_auth: bool) -> bool {
    !has_vault_auth && options.cdp_url.is_none()
}

/// Returns true if a cookie name is a known WAF / anti-bot clearance or
/// challenge-verified session token.
pub(crate) fn is_clearance_cookie_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let bytes = trimmed.as_bytes();
    trimmed.eq_ignore_ascii_case("cf_clearance")
        || trimmed.eq_ignore_ascii_case("__cf_bm")
        || trimmed.eq_ignore_ascii_case("_vercel_jwt")
        || trimmed.eq_ignore_ascii_case("_vcrcs")
        || trimmed.eq_ignore_ascii_case("_abck")
        || trimmed.eq_ignore_ascii_case("bm_sz")
        || trimmed.eq_ignore_ascii_case("bm_sv")
        || trimmed.eq_ignore_ascii_case("ak_bmsc")
        || trimmed.eq_ignore_ascii_case("datadome")
        || trimmed.eq_ignore_ascii_case("aws-waf-token")
        || trimmed.eq_ignore_ascii_case("reese84")
        || trimmed.eq_ignore_ascii_case("pxcts")
        || starts_with_ascii_ci(bytes, b"cf_chl_")
        || starts_with_ascii_ci(bytes, b"_px")
        || starts_with_ascii_ci(bytes, b"incap_ses")
        || starts_with_ascii_ci(bytes, b"visid_incap")
        || starts_with_ascii_ci(bytes, b"nlbi_")
        || starts_with_ascii_ci(bytes, b"__ddg")
        || starts_with_ascii_ci(bytes, b"anubis")
}

fn response_has_set_cookie(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && !v.trim().is_empty())
}

fn response_has_clearance_cookie(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        if !k.eq_ignore_ascii_case("set-cookie") {
            return false;
        }
        let pair = v.split(';').next().unwrap_or("");
        pair.split_once('=')
            .is_some_and(|(name, value)| !value.trim().is_empty() && is_clearance_cookie_name(name))
    })
}

/// Harvest `Set-Cookie` headers from a clean response into a [`SessionHandoffJar`]
/// paired with the active coherent browser fingerprint profile.
pub(crate) fn harvest_handoff_cookies(
    jar: &SessionHandoffJar,
    origin_url: &str,
    headers: &[(String, String)],
    impersonate: Option<&str>,
    ttl: Option<Duration>,
) -> usize {
    if !response_has_set_cookie(headers) {
        return 0;
    }
    let profile_name = impersonate.unwrap_or("chrome_147");
    let profile = CoherentFingerprintProfile::from_impersonate(profile_name)
        .or_else(|_| CoherentFingerprintProfile::from_impersonate("chrome"));
    let Ok(profile) = profile else {
        return 0;
    };
    jar.store_from_response(origin_url, profile, headers, ttl)
        .unwrap_or(0)
}

/// Browser engine selection order when escalating to or running on the browser tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BrowserEngineOrder {
    /// Explicit `--chrome-path` pin (no fallback).
    PinnedChrome,
    /// Explicit `--obscura-path` pin (no fallback).
    PinnedObscura,
    /// Explicit `--cdp-url` remote endpoint (no local launch).
    RemoteCdp,
    /// Native Chrome first (fast-exit + stealth + Turnstile solver); fall back
    /// to Obscura only if Native Chrome is unavailable, fails, or hits a bot-wall.
    NativeChromeFirst,
    /// Obscura first (when Native Chrome is unavailable or explicitly demoted
    /// on this domain by the ledger).
    ObscuraFirst,
}

/// Choose browser engine order for escalation or direct browser execution.
///
/// Prefers **Native Chrome first** whenever Chrome is installed unless the user
/// pinned an explicit engine or the domain ledger explicitly demoted Native
/// Chrome to Obscura on this domain.
pub(crate) fn select_browser_engine_order(
    options: &RequestOptions,
    selection: &BackendSelection,
    has_installed_chrome: bool,
    has_installed_obscura: bool,
) -> BrowserEngineOrder {
    if options.cdp_url.is_some() {
        return BrowserEngineOrder::RemoteCdp;
    }
    if options.obscura_path.is_some() {
        return BrowserEngineOrder::PinnedObscura;
    }
    if options.chrome_path.is_some() {
        return BrowserEngineOrder::PinnedChrome;
    }
    if !has_installed_chrome && has_installed_obscura {
        return BrowserEngineOrder::ObscuraFirst;
    }
    if selection.primary == FetchBackend::Obscura
        && matches!(
            selection.graduation.stage,
            GraduationStage::ObscuraFallback { .. }
        )
        && has_installed_obscura
    {
        return BrowserEngineOrder::ObscuraFirst;
    }
    BrowserEngineOrder::NativeChromeFirst
}

/// Discover an installed Native Chrome/Chromium/Brave executable when no
/// explicit `--chrome-path`, `--obscura-path`, or `--cdp-url` is provided.
///
/// Precedence:
/// 1. `RUSTSCRAPLING_CHROME_PATH` environment variable
/// 2. Managed Chrome installation recorded by `rustscrapling install chrome`
/// 3. System `PATH` lookup (`google-chrome`, `google-chrome-stable`,
///    `chromium`, `chromium-browser`, `brave`, `brave-browser`)
/// 4. Well-known system install paths and Playwright browser caches
pub(crate) fn discover_native_chrome() -> Option<std::path::PathBuf> {
    discover_native_chrome_with(
        std::env::var_os("RUSTSCRAPLING_CHROME_PATH"),
        rustscrapling_browser::installed::installed_chrome(),
        std::env::var_os("PATH"),
        std::env::var_os("HOME").map(std::path::PathBuf::from),
    )
}

pub(crate) fn discover_native_chrome_with(
    env_chrome_path: Option<std::ffi::OsString>,
    managed_chrome: Option<std::path::PathBuf>,
    search_path: Option<std::ffi::OsString>,
    home_dir: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    if let Some(p) = env_chrome_path.map(std::path::PathBuf::from) {
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = managed_chrome {
        if p.is_file() {
            return Some(p);
        }
    }
    #[cfg(windows)]
    const PATH_CANDIDATES: &[&str] = &["chrome.exe", "brave.exe", "msedge.exe"];
    #[cfg(not(windows))]
    const PATH_CANDIDATES: &[&str] = &[
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "brave",
        "brave-browser",
    ];
    if let Some(ref path_var) = search_path {
        let dirs: Vec<std::path::PathBuf> = std::env::split_paths(path_var).collect();
        for name in PATH_CANDIDATES {
            for dir in &dirs {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    const SYSTEM_CANDIDATES: &[&str] = &[
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    #[cfg(all(unix, not(target_os = "macos")))]
    const SYSTEM_CANDIDATES: &[&str] = &[
        "/opt/brave-bin/brave",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/brave-browser",
    ];
    #[cfg(windows)]
    const SYSTEM_CANDIDATES: &[&str] = &[];
    for path in SYSTEM_CANDIDATES {
        let candidate = std::path::PathBuf::from(path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(home) = home_dir {
        if let Some(pw) = discover_playwright_chrome(&home.join(".cache").join("ms-playwright")) {
            return Some(pw);
        }
    }
    None
}

fn discover_playwright_chrome(playwright_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let entries = std::fs::read_dir(playwright_dir).ok()?;
    let mut full_chrome: Vec<std::path::PathBuf> = Vec::new();
    let mut headless_shell: Vec<std::path::PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let dir = entry.path();
        if name_str.starts_with("chromium-") {
            let linux_bin = dir.join("chrome-linux").join("chrome");
            if linux_bin.is_file() {
                full_chrome.push(linux_bin);
            }
        } else if name_str.starts_with("chromium_headless_shell-") {
            if let Ok(sub_entries) = std::fs::read_dir(&dir) {
                for sub in sub_entries.flatten() {
                    let sub_name = sub.file_name();
                    if sub_name
                        .to_str()
                        .is_some_and(|s| s.starts_with("chrome-headless-shell-"))
                    {
                        let bin = sub.path().join("chrome-headless-shell");
                        if bin.is_file() {
                            headless_shell.push(bin);
                        }
                    }
                }
            }
        }
    }
    full_chrome.sort();
    if let Some(newest) = full_chrome.pop() {
        return Some(newest);
    }
    headless_shell.sort();
    headless_shell.pop()
}

/// Whether an `auto` HTTP response that negotiated `Accept: text/markdown`
/// should be retried once with standard HTML `Accept` headers.
///
/// Some documentation sites (e.g. `nuxt.com`) redirect `Accept: text/markdown`
/// requests to a `.md` route that returns 404 while the standard HTML route
/// redirects cleanly to 200 OK.
pub(crate) fn should_retry_without_markdown_negotiation(
    negotiated_markdown: bool,
    status: u16,
) -> bool {
    negotiated_markdown && !(200..300).contains(&status)
}

/// Compute the browser-tier timeout budget from the remaining overall command
/// deadline right before escalating to or running on the browser tier.
///
/// Reserves a small 1s extraction/shutdown margin when ample budget remains
/// (`> 5s`), avoiding artificial starvation (e.g. losing 3s on a 25s Turnstile
/// budget) while never over-promising past the outer command deadline.
pub(crate) fn compute_remaining_browser_budget(remaining: Duration) -> Duration {
    if remaining > Duration::from_secs(5) {
        remaining.saturating_sub(Duration::from_secs(1))
    } else {
        remaining.max(Duration::from_secs(1))
    }
}

/// Whether `execute_tier_inner` may run the zero-browser-setup HTTP fast path
/// before probing/initializing `BrowserLane` (#386).
#[allow(clippy::too_many_arguments)]
pub(crate) fn auto_http_fast_path_eligible(
    tier: FetchTier,
    options: &RequestOptions,
    has_mirror: bool,
    has_distill: bool,
    has_adapter: bool,
    has_rate_limiter: bool,
    has_auth_grant: bool,
    lb: Option<&rustscrapling_fetch::LimitBreakRuntime>,
    target: &str,
) -> bool {
    if tier != FetchTier::Auto {
        return false;
    }
    if options.unfold
        || options.warmup
        || options.archive_fallback
        || options.cdp_url.is_some()
        || options.network_idle
        || options.wait.is_some()
        || options.wait_selector.is_some()
        || has_mirror
        || has_distill
        || has_adapter
        || has_rate_limiter
        || has_auth_grant
    {
        return false;
    }
    if let Some(runtime) = lb {
        if let Some(pb) = runtime.match_playbook_url(target) {
            if pb.spec.wait_selector.is_some()
                || pb.spec.preferred_tier.as_deref().is_some_and(|t| {
                    t.eq_ignore_ascii_case("browser") || t.eq_ignore_ascii_case("headed")
                })
                || !pb.spec.alternates.is_empty()
                || !pb.spec.headers.is_empty()
            {
                return false;
            }
        }
    }
    true
}

fn http_error_is_escalatable(err: &rustscrapling_http::HttpError) -> bool {
    match err.kind {
        rustscrapling_http::ErrorKind::Dns | rustscrapling_http::ErrorKind::ConnectionRefused => {
            false
        }
        rustscrapling_http::ErrorKind::Tls => {
            !rustscrapling_http::is_tls_cert_verification_error(&err.message.to_ascii_lowercase())
        }
        rustscrapling_http::ErrorKind::Transport => !err.is_connection_refused(),
        rustscrapling_http::ErrorKind::Timeout
        | rustscrapling_http::ErrorKind::TlsHandshake
        | rustscrapling_http::ErrorKind::ConnectionReset
        | rustscrapling_http::ErrorKind::UnexpectedEof
        | rustscrapling_http::ErrorKind::Proxy => true,
        _ => false,
    }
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
            let mut client = HttpClient::new(transport_options_with_persona(
                options,
                persona.as_ref().map(|(p, _)| p),
            ))
            .map_err(|e| error(e.kind.as_str(), &e.message, "Check network options"))?;
            let handoff_eligible = handoff_jar_eligible(options, vault_auth.is_some());
            if handoff_eligible {
                client = client.with_handoff_jar(global_handoff_jar().clone());
            }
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
            let chrome_no_sandbox =
                options.chrome_no_sandbox || rustscrapling_browser::chrome_no_sandbox_from_env();
            let auth_runtime = crate::auth_cdp::runtime_for_url(
                target,
                options.chrome_path.clone(),
                chrome_no_sandbox,
                Duration::from_secs(options.timeout),
            );
            let effective_tier = if options.unfold && tier == FetchTier::Auto {
                FetchTier::Browser
            } else {
                tier
            };
            let mut req = HttpRequest::get(target);
            if let Some((p, _)) = &persona {
                p.apply_to_http_request(&mut req);
            } else {
                fingerprint.apply_to_http_request(&mut req);
            }
            if let Some(ref va) = vault_auth {
                req = va.apply_to_http_request(req);
            }
            let negotiated_markdown =
                should_negotiate_markdown(options, effective_tier == FetchTier::Auto);
            let html_req = req.clone();
            if negotiated_markdown {
                req = req.prefer_markdown();
            }

            let map_fetch_err = |err: rustscrapling_fetch::FetchError| -> String {
                if let Some(ref va) = vault_auth {
                    if let Some(status @ (401 | 403)) = err.status {
                        return va.session_expired_error(status);
                    }
                    return va.redact_text(&fetch_error_with_proxy_context(err, proxy_active));
                }
                fetch_error_with_proxy_context(err, proxy_active)
            };

            // Fast path for `FetchTier::Auto` (#386): try HTTP first without
            // probing/initializing `BrowserLane` on disk. Clean HTTP responses
            // return immediately; concrete bot-wall / JS-shell / empty-body /
            // escalatable transport errors lazily open `BrowserLane` and
            // escalate directly to `FetchTier::Browser` without repeating the
            // HTTP round-trip.
            let mut pre_browser_trace: Option<TierAttemptTrace> = None;
            let mut thin_http_fallback: Option<FetchResponse> = None;
            let mut defect_fallback: Option<rustscrapling_fetch::FetchError> = None;
            let mut escalate_from_browser = false;
            let bandit_now_secs = now_unix_secs();
            let (bandit_plan, rendering_prediction) =
                plan_backend_and_prediction(target, options, effective_tier, bandit_now_secs);

            let http_fast_eligible = auto_http_fast_path_eligible(
                tier,
                options,
                mirror_router.is_some(),
                distill_store.is_some(),
                adapter_store.is_some(),
                rate_limiter.is_some(),
                auth_runtime.is_some(),
                lb.as_deref(),
                target,
            );
            let has_active_handoff = handoff_eligible
                && url::Url::parse(target)
                    .ok()
                    .is_some_and(|u| global_handoff_jar().has_active_session(&u));
            let predictor_skips_http = rendering_prediction
                .is_some_and(|p| p.rendering_type == RenderingType::Browser)
                && available_backends_for_options(effective_tier, options)
                    .contains(&FetchBackend::NativeChrome);
            let bandit_skips_http = !has_active_handoff
                && (matches!(
                    bandit_plan.primary,
                    FetchBackend::NativeChrome | FetchBackend::Obscura
                ) || predictor_skips_http);

            if http_fast_eligible && bandit_skips_http {
                escalate_from_browser = true;
            } else if http_fast_eligible {
                let remaining =
                    deadline.saturating_duration_since(tokio::time::Instant::now());
                let http_budget = policy
                    .http_tier_timeout
                    .unwrap_or(Duration::from_secs(options.timeout))
                    .min(remaining);
                let http_started = Instant::now();
                let fast_outcome =
                    tokio::time::timeout(http_budget, client.request(req.clone())).await;
                let http_ms = http_started.elapsed().as_millis() as u64;

                match fast_outcome {
                    Ok(Ok(mut http_resp)) => {
                        if should_retry_without_markdown_negotiation(
                            negotiated_markdown,
                            http_resp.status,
                        ) {
                            let retry_budget = http_budget
                                .saturating_sub(http_started.elapsed())
                                .min(
                                    deadline
                                        .saturating_duration_since(tokio::time::Instant::now()),
                                );
                            if retry_budget >= Duration::from_millis(500) {
                                if let Ok(Ok(retry_resp)) = tokio::time::timeout(
                                    retry_budget,
                                    client.request(html_req.clone()),
                                )
                                .await
                                {
                                    if (200..300).contains(&retry_resp.status) {
                                        http_resp = retry_resp;
                                    }
                                }
                            }
                        }
                        let mut frames = Vec::new();
                        if (200..300).contains(&http_resp.status)
                            && !rustscrapling_http::has_markdown_content_type(&http_resp.headers)
                            && body_mentions_frameset(&http_resp.body)
                        {
                            if let Ok(decoded) = ContentInput::from(&http_resp).decode_source() {
                                if let Some(fs) = rustscrapling_fetch::fetch_frameset_html(
                                    &client,
                                    &decoded,
                                    &http_resp.final_url,
                                )
                                .await
                                {
                                    http_resp.body = fs.combined_html.into_bytes();
                                    http_resp.headers.retain(|(k, _)| {
                                        !k.eq_ignore_ascii_case("content-type")
                                    });
                                    http_resp.headers.push((
                                        "Content-Type".into(),
                                        "text/html; charset=utf-8".into(),
                                    ));
                                    frames = fs.frames;
                                }
                            }
                        }

                        match classify_auto_http_response(
                            http_resp.status,
                            &http_resp.headers,
                            &http_resp.body,
                            &http_resp.final_url,
                        ) {
                            AutoHttpEscalation::StayHttp => {
                                if handoff_eligible
                                    && (200..300).contains(&http_resp.status)
                                    && response_has_clearance_cookie(&http_resp.headers)
                                {
                                    harvest_handoff_cookies(
                                        global_handoff_jar(),
                                        &http_resp.final_url,
                                        &http_resp.headers,
                                        options.impersonate.as_deref(),
                                        None,
                                    );
                                }
                                let outcome = if (200..300).contains(&http_resp.status) {
                                    OutcomeKind::EffectiveSuccess
                                } else {
                                    OutcomeKind::ThinContent
                                };
                                record_global_observation(
                                    &http_resp.final_url,
                                    BackendObservation {
                                        backend: FetchBackend::Http,
                                        outcome,
                                        latency_ms: http_ms,
                                        meaningful_chars: http_resp.body.len(),
                                        timestamp_secs: bandit_now_secs,
                                    },
                                );
                                let mut resp = FetchResponse::from(http_resp)
                                    .with_fingerprint(Some(fingerprint.metadata()));
                                resp.frames = frames;
                                resp.tier_attempts.push(TierAttemptTrace {
                                    tier: FetchTier::Http,
                                    outcome: "ok".into(),
                                    deadline: None,
                                    elapsed_ms: http_ms,
                                });
                                return Ok((resp, None));
                            }
                            AutoHttpEscalation::EscalateBrowser(reason) => {
                                if has_active_handoff
                                    && matches!(reason, "blocked" | "soft_404_bot_wall")
                                {
                                    global_handoff_jar().invalidate_origin(target);
                                    global_handoff_jar().invalidate_origin(&http_resp.final_url);
                                }
                                record_global_observation(
                                    &http_resp.final_url,
                                    BackendObservation {
                                        backend: FetchBackend::Http,
                                        outcome: classify_escalation_outcome(reason),
                                        latency_ms: http_ms,
                                        meaningful_chars: 0,
                                        timestamp_secs: bandit_now_secs,
                                    },
                                );
                                pre_browser_trace = Some(TierAttemptTrace {
                                    tier: FetchTier::Http,
                                    outcome: reason.into(),
                                    deadline: None,
                                    elapsed_ms: http_ms,
                                });
                                if reason == "js_shell" {
                                    let mut thin = FetchResponse::from(http_resp)
                                        .with_fingerprint(Some(fingerprint.metadata()));
                                    thin.frames = frames;
                                    thin_http_fallback = Some(thin);
                                    escalate_from_browser = true;
                                } else if reason == "client_redirect" || http_resp.status == 203 {
                                    // Let Fetcher follow client-side meta-refresh or HTTP 203
                                    // interstitial challenges over HTTP before escalating to browser.
                                    escalate_from_browser = false;
                                } else {
                                    let hitl_hint = hitl_handoff_hint_for_response(
                                        http_resp.status,
                                        &http_resp.headers,
                                        &http_resp.body,
                                        &http_resp.final_url,
                                    )
                                    .map(|(_, h)| h);
                                    let mut defect = content_defect(
                                        http_resp.status,
                                        &http_resp.headers,
                                        &http_resp.body,
                                        FetchTier::Http,
                                        &http_resp.final_url,
                                    )
                                    .unwrap_or_else(|| {
                                        rustscrapling_fetch::FetchError::new(
                                            FetchErrorKind::Blocked,
                                            format!(
                                                "WAF/bot-wall detected on HTTP {} ({reason})",
                                                http_resp.status
                                            ),
                                            "Retry with a browser engine or residential proxy",
                                        )
                                    });
                                    if let Some(hint) = hitl_hint {
                                        defect.hint = hint;
                                    }
                                    defect_fallback = Some(defect);
                                    escalate_from_browser = true;
                                }
                            }
                        }
                    }
                    Ok(Err(http_err)) => {
                        record_global_observation(
                            target,
                            BackendObservation {
                                backend: FetchBackend::Http,
                                outcome: OutcomeKind::TransportError,
                                latency_ms: http_ms,
                                meaningful_chars: 0,
                                timestamp_secs: bandit_now_secs,
                            },
                        );
                        if !http_error_is_escalatable(&http_err) {
                            let hint = if http_err.is_connection_refused() {
                                "Check that the target host and port are reachable and accepting connections"
                            } else {
                                match http_err.kind {
                                    rustscrapling_http::ErrorKind::Dns => "Check DNS and hostname",
                                    rustscrapling_http::ErrorKind::Tls => {
                                        "Check CA trust; do not disable certificate verification"
                                    }
                                    _ => http_err.hint(),
                                }
                            };
                            return Err(failure(
                                http_err.kind.as_str(),
                                &http_err.message,
                                hint,
                                http_err.status,
                                None,
                                &[],
                                None,
                            ));
                        }
                        pre_browser_trace = Some(TierAttemptTrace {
                            tier: FetchTier::Http,
                            outcome: http_err.kind.as_str().into(),
                            deadline: (http_err.kind == rustscrapling_http::ErrorKind::Timeout)
                                .then(|| rustscrapling_fetch::DEADLINE_TIER_HTTP.to_owned()),
                            elapsed_ms: http_ms,
                        });
                        let err_hint = http_err.hint().to_string();
                        defect_fallback = Some(rustscrapling_fetch::FetchError::new(
                            FetchErrorKind::Transport,
                            http_err.message,
                            err_hint,
                        ));
                        escalate_from_browser = true;
                    }
                    Err(_) => {
                        pre_browser_trace = Some(TierAttemptTrace {
                            tier: FetchTier::Http,
                            outcome: FetchErrorKind::Timeout.as_str().into(),
                            deadline: Some(rustscrapling_fetch::DEADLINE_TIER_HTTP.to_owned()),
                            elapsed_ms: http_ms,
                        });
                        defect_fallback = Some(
                            rustscrapling_fetch::FetchError::new(
                                FetchErrorKind::Timeout,
                                format!("HTTP tier timed out after {}ms", http_budget.as_millis()),
                                "increase --timeout",
                            )
                            .with_deadline(rustscrapling_fetch::DEADLINE_TIER_HTTP.to_owned()),
                        );
                        escalate_from_browser = true;
                    }
                }
            }

            let build_fetcher = |http_client: HttpClient,
                                 fetch_policy: FetchPolicy,
                                 lane_backend: Option<std::sync::Arc<dyn rustscrapling_fetch::BrowserBackend>>|
             -> Fetcher {
                let mut f = Fetcher::new(http_client, fetch_policy)
                    .with_fingerprint(fingerprint.clone());
                if let Some(router) = &mirror_router {
                    f = f.with_mirror_router(std::sync::Arc::clone(router));
                }
                if let Some(store) = &distill_store {
                    f = f.with_distill_store(std::sync::Arc::clone(store));
                }
                if let Some(store) = &adapter_store {
                    f = f.with_adapter_store(std::sync::Arc::clone(store));
                }
                if let Some(lb_runtime) = &lb {
                    f = f.with_limitbreak(std::sync::Arc::clone(lb_runtime));
                }
                if let Some(rl) = rate_limiter {
                    f = f.with_rate_limiter(rl.clone());
                }
                if let Some(backend) = lane_backend {
                    f = f.with_browser(backend);
                }
                f
            };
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
            let pre_extract = rustscrapling_browser::PreExtractOptions {
                unfold: options.unfold,
                extract_charts: options.output_controls.charts,
                ..Default::default()
            };
            let effective_init_script =
                compose_browser_init_script(persona.as_ref().map(|(p, _)| p), init_script);
            let lane_fingerprint = browser_lane_fingerprint_with_persona(
                options,
                persona.is_some(),
                &fingerprint,
            );
            let installed_chrome = if options.chrome_path.is_none()
                && options.obscura_path.is_none()
                && options.cdp_url.is_none()
            {
                discover_native_chrome()
            } else {
                None
            };
            let installed_obscura = if options.chrome_path.is_none()
                && options.obscura_path.is_none()
                && options.cdp_url.is_none()
            {
                rustscrapling_browser::installed::obscura_executable_if_allowed()
            } else {
                None
            };
            let engine_order = select_browser_engine_order(
                options,
                &bandit_plan,
                installed_chrome.is_some(),
                installed_obscura.is_some(),
            );
            let (primary_chrome_path, primary_obscura_path, primary_browser_backend) =
                match engine_order {
                    BrowserEngineOrder::PinnedChrome => {
                        (options.chrome_path.clone(), None, FetchBackend::NativeChrome)
                    }
                    BrowserEngineOrder::PinnedObscura => {
                        (None, options.obscura_path.clone(), FetchBackend::Obscura)
                    }
                    BrowserEngineOrder::RemoteCdp => (None, None, FetchBackend::NativeChrome),
                    BrowserEngineOrder::NativeChromeFirst => {
                        (installed_chrome.clone(), None, FetchBackend::NativeChrome)
                    }
                    BrowserEngineOrder::ObscuraFirst => {
                        (None, installed_obscura.clone(), FetchBackend::Obscura)
                    }
                };
            let lane = BrowserLane::open_configured(crate::browser_adapter::BrowserLaneOptions {
                chrome_path: primary_chrome_path,
                obscura_path: primary_obscura_path,
                endpoint: options.cdp_url.clone(),
                proxy: options.proxy.clone(),
                init_script: effective_init_script.clone(),
                wait: wait_policy.clone(),
                chrome_no_sandbox,
                pre_extract: pre_extract.clone(),
                limitbreak: lb.clone(),
                fingerprint: lane_fingerprint.clone(),
                explicit_timezone,
                disable_auto_install: false,
            });
            if lane.is_none() && escalate_from_browser {
                if let Some(mut thin) = thin_http_fallback {
                    if let Some(trace) = pre_browser_trace {
                        thin.tier_attempts.push(trace);
                    }
                    return Ok((thin, None));
                }
                if let Some(err) = defect_fallback {
                    return Err(map_fetch_err(err));
                }
            }
            if tier == FetchTier::Auto {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                policy.browser_timeout = Some(compute_remaining_browser_budget(remaining));
            }
            let mut fetcher = build_fetcher(
                client.clone(),
                policy.clone(),
                lane.as_ref().map(|l| l.backend()),
            );
            if let Some(auth_runtime) = auth_runtime {
                fetcher = fetcher.with_auth(auth_runtime);
            }
            let tier_exec_started = Instant::now();
            let mut outcome = if escalate_from_browser {
                tokio::time::timeout_at(
                    deadline,
                    fetcher.fetch_from(html_req.clone(), FetchTier::Browser),
                )
                .await
            } else {
                tokio::time::timeout_at(deadline, fetcher.fetch(req.clone(), effective_tier)).await
            };
            let mut tier_exec_ms = tier_exec_started.elapsed().as_millis() as u64;
            let mut active_browser_backend = primary_browser_backend;
            // Close the primary browser before any fallback or runtime shutdown,
            // so throwaway profiles are deleted while child handles are still valid.
            if let Some(lane) = lane {
                lane.shutdown().await;
            }

            // Native-First -> Obscura fallback: if Native Chrome was selected first
            // and failed, hit a post-escalation bot-wall, or timed out with budget
            // remaining, record the NativeChrome failure and fall back to Obscura.
            let primary_hit_bot_wall = matches!(
                &outcome,
                Ok(Ok(resp))
                    if resp.tier != FetchTier::Http
                        && is_post_escalation_bot_wall(
                            resp.status,
                            &resp.headers,
                            &resp.body,
                            &resp.final_url,
                        )
            );
            let should_fallback_to_obscura = engine_order == BrowserEngineOrder::NativeChromeFirst
                && installed_obscura.is_some()
                && (primary_hit_bot_wall || !matches!(&outcome, Ok(Ok(_))))
                && deadline.saturating_duration_since(tokio::time::Instant::now())
                    >= Duration::from_secs(2);
            if should_fallback_to_obscura {
                let fail_outcome = if primary_hit_bot_wall
                    || matches!(
                        &outcome,
                        Ok(Err(err)) if err.kind == FetchErrorKind::Blocked
                    ) {
                    OutcomeKind::BotWallOrSoft404
                } else {
                    OutcomeKind::TransportError
                };
                record_global_observation(
                    target,
                    BackendObservation {
                        backend: FetchBackend::NativeChrome,
                        outcome: fail_outcome,
                        latency_ms: tier_exec_ms,
                        meaningful_chars: 0,
                        timestamp_secs: bandit_now_secs,
                    },
                );
                let fallback_lane =
                    BrowserLane::open_configured(crate::browser_adapter::BrowserLaneOptions {
                        chrome_path: None,
                        obscura_path: installed_obscura,
                        endpoint: None,
                        proxy: options.proxy.clone(),
                        init_script: effective_init_script,
                        wait: wait_policy,
                        chrome_no_sandbox,
                        pre_extract,
                        limitbreak: lb.clone(),
                        fingerprint: lane_fingerprint,
                        explicit_timezone,
                        disable_auto_install: false,
                    });
                if let Some(fb_lane) = fallback_lane {
                    if tier == FetchTier::Auto {
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        policy.browser_timeout = Some(compute_remaining_browser_budget(remaining));
                    }
                    let fb_fetcher =
                        build_fetcher(client, policy, Some(fb_lane.backend()));
                    let fb_started = Instant::now();
                    outcome = if escalate_from_browser {
                        tokio::time::timeout_at(
                            deadline,
                            fb_fetcher.fetch_from(html_req, FetchTier::Browser),
                        )
                        .await
                    } else {
                        tokio::time::timeout_at(
                            deadline,
                            fb_fetcher.fetch(req, effective_tier),
                        )
                        .await
                    };
                    tier_exec_ms = fb_started.elapsed().as_millis() as u64;
                    active_browser_backend = FetchBackend::Obscura;
                    fb_lane.shutdown().await;
                }
            }

            match outcome {
                Ok(Ok(mut resp)) => {
                    let served_backend = if resp
                        .source
                        .as_ref()
                        .is_some_and(|s| s.via == "ssr_hydration")
                    {
                        FetchBackend::Tier15Ssr
                    } else if resp.tier == FetchTier::Http {
                        FetchBackend::Http
                    } else {
                        active_browser_backend
                    };
                    // Post-escalation Zero-Bot-Wall guarantee: never silently return
                    // a WAF/challenge interstitial from `auto` as a fake success.
                    if tier == FetchTier::Auto
                        && resp.tier != FetchTier::Http
                        && is_post_escalation_bot_wall(
                            resp.status,
                            &resp.headers,
                            &resp.body,
                            &resp.final_url,
                        )
                    {
                        record_global_observation(
                            &resp.final_url,
                            BackendObservation {
                                backend: served_backend,
                                outcome: OutcomeKind::BotWallOrSoft404,
                                latency_ms: tier_exec_ms,
                                meaningful_chars: 0,
                                timestamp_secs: bandit_now_secs,
                            },
                        );
                        let hitl_hint = hitl_handoff_hint_for_response(
                            resp.status,
                            &resp.headers,
                            &resp.body,
                            &resp.final_url,
                        )
                        .map(|(_, h)| h);
                        let mut err = content_defect(
                            resp.status,
                            &resp.headers,
                            &resp.body,
                            FetchTier::Browser,
                            &resp.final_url,
                        )
                        .unwrap_or_else(|| {
                            rustscrapling_fetch::FetchError::new(
                                FetchErrorKind::Blocked,
                                format!(
                                    "WAF/bot-wall persisted after browser escalation (HTTP {})",
                                    resp.status
                                ),
                                "Retry with --proxy, --headed, or a different browser engine",
                            )
                        });
                        if let Some(hint) = hitl_hint {
                            err.hint = hint;
                        }
                        if let Some(trace) = pre_browser_trace {
                            err.attempts.insert(0, http_tier_attempt(trace));
                        }
                        return Err(map_fetch_err(err));
                    }
                    if handoff_eligible
                        && (200..300).contains(&resp.status)
                        && (resp.tier != FetchTier::Http
                            || response_has_clearance_cookie(&resp.headers))
                    {
                        harvest_handoff_cookies(
                            global_handoff_jar(),
                            &resp.final_url,
                            &resp.headers,
                            options.impersonate.as_deref(),
                            None,
                        );
                    }
                    let served_outcome = if resp.degraded.is_some() {
                        OutcomeKind::ThinContent
                    } else if (200..300).contains(&resp.status) && !resp.body.is_empty() {
                        OutcomeKind::EffectiveSuccess
                    } else {
                        OutcomeKind::ThinContent
                    };
                    record_global_observation(
                        &resp.final_url,
                        BackendObservation {
                            backend: served_backend,
                            outcome: served_outcome,
                            latency_ms: tier_exec_ms,
                            meaningful_chars: resp.body.len(),
                            timestamp_secs: bandit_now_secs,
                        },
                    );
                    if let Some(trace) = pre_browser_trace {
                        resp.tier_attempts.insert(0, trace);
                    }
                    Ok((resp, None))
                }
                Ok(Err(err)) => {
                    let err_outcome = if err.kind == FetchErrorKind::Blocked {
                        OutcomeKind::BotWallOrSoft404
                    } else {
                        OutcomeKind::TransportError
                    };
                    record_global_observation(
                        target,
                        BackendObservation {
                            backend: active_browser_backend,
                            outcome: err_outcome,
                            latency_ms: tier_exec_ms,
                            meaningful_chars: 0,
                            timestamp_secs: bandit_now_secs,
                        },
                    );
                    if let Some(mut thin) = thin_http_fallback {
                        thin.degraded = Some(DegradedInfo {
                            reason: format!("browser_{}", err.kind.as_str()),
                            tier_tried: "browser".into(),
                        });
                        if let Some(trace) = pre_browser_trace {
                            thin.tier_attempts.push(trace);
                        }
                        return Ok((thin, None));
                    }
                    // Without a usable browser the HTTP tier's own verdict is
                    // the answer, as it is when no browser is configured.
                    let mut err = match defect_fallback {
                        Some(defect) if err.kind == FetchErrorKind::BrowserUnavailable => {
                            let mut defect = defect;
                            defect.attempts = err.attempts;
                            defect.final_url = defect.final_url.or(err.final_url);
                            defect
                        }
                        _ => err,
                    };
                    if let Some(trace) = pre_browser_trace {
                        err.attempts.insert(0, http_tier_attempt(trace));
                    }
                    Err(map_fetch_err(err))
                }
                Err(_) => {
                    if let Some(mut thin) = thin_http_fallback {
                        thin.degraded = Some(DegradedInfo {
                            reason: "browser_timeout".into(),
                            tier_tried: "browser".into(),
                        });
                        if let Some(trace) = pre_browser_trace {
                            thin.tier_attempts.push(trace);
                        }
                        return Ok((thin, None));
                    }
                    Err(over_budget(options))
                }
            }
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
    let mut decoded_html_for_inject: Option<String> = None;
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
        let res = extract(
            &html,
            ExtractOptions {
                page_url: None,
                query: options.query.as_deref(),
                content_language: None,
            },
        )
        .map_err(|msg| error("parse", &msg, "Inspect the input HTML"))?;
        if options.output_controls.tables || options.output_controls.charts {
            decoded_html_for_inject = Some(html);
        }
        res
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
        inject_extracted_tables(
            &mut document,
            &raw,
            None,
            decoded_html_for_inject.as_deref(),
        )?;
    }
    if options.output_controls.charts {
        inject_extracted_charts(&mut document, &raw, decoded_html_for_inject.as_deref())?;
    }
    emit_output(document, options, Some(&parsed), None)
}
