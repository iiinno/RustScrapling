//! Resolver, option, persona, browser-lane, budget, and error builders for CLI network commands.

use std::time::Duration;

use rustscrapling_browser::InitScript;
use rustscrapling_extract::PdfError;
use rustscrapling_fetch::{
    FetchError, FetchErrorKind, FingerprintOverrides, FingerprintProfile, Persona,
    PersonaAuditReport,
};
use rustscrapling_http::HttpOptions;
use rustscrapling_http::Protocol;
use serde_json::{json, Value};

use super::{OutputFormat, RequestOptions};

pub(super) fn should_negotiate_markdown(
    options: &RequestOptions,
    default_markdown_intent: bool,
) -> bool {
    !matches!(options.format, OutputFormat::Html)
        && (default_markdown_intent
            || matches!(options.format, OutputFormat::Md)
            || options.llms_txt)
}

pub(super) fn attach_native_markdown_metadata(
    document: &mut Value,
    decoded: &str,
    source: Option<rustscrapling_http::NativeMarkdownSource>,
) {
    let Some(source) = source else {
        return;
    };
    document["native_markdown"] = json!(true);
    document["native_markdown_source"] = json!(source.as_str());
    if let Some(meta) = document.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.insert("native_markdown".to_owned(), json!(true));
        meta.insert("native_markdown_source".to_owned(), json!(source.as_str()));
    }
    if let Some(content) = document.get_mut("content").and_then(Value::as_object_mut) {
        content.insert("html".to_owned(), json!(""));
    }
    let sections = rustscrapling_extract::outline::parse_markdown_sections(decoded);
    if !sections.is_empty() {
        if document
            .get("headings")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        {
            let headings: Vec<String> = sections.iter().map(|s| s.title.clone()).collect();
            document["headings"] = json!(headings);
        }
        if let Some(h1) = sections.iter().find(|s| s.level == 1) {
            if let Some(meta) = document.get_mut("metadata").and_then(Value::as_object_mut) {
                meta.entry("title".to_owned())
                    .or_insert_with(|| json!(h1.title));
            }
        }
    }
}

pub(super) fn attach_archive_metadata(
    document: &mut Value,
    archive: Option<&rustscrapling_fetch::ArchiveMetadata>,
) {
    let Some(archive) = archive else {
        return;
    };
    attach_archive_metadata_fields(document, archive);
}

pub(super) fn attach_archive_metadata_fields(
    document: &mut Value,
    archive: &rustscrapling_fetch::ArchiveMetadata,
) {
    document["archived"] = json!(true);
    document["archive_source"] = json!(archive.source);
    document["archive_timestamp"] = json!(archive.timestamp);
    document["archive_date"] = json!(archive.date);
    document["archive_url"] = json!(archive.archive_url);
    if let Some(meta) = document.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.insert("archived".to_owned(), json!(true));
        meta.insert("archive_source".to_owned(), json!(archive.source));
        meta.insert("archive_timestamp".to_owned(), json!(archive.timestamp));
        meta.insert("archive_date".to_owned(), json!(archive.date));
        meta.insert("archive_url".to_owned(), json!(archive.archive_url));
    }
}

pub(super) fn attach_mirror_metadata(
    document: &mut Value,
    mirror: Option<&rustscrapling_fetch::MirrorMetadata>,
) {
    let Some(mirror) = mirror else {
        return;
    };
    document["mirror_routed"] = json!(true);
    document["mirror_id"] = json!(mirror.mirror_id);
    document["mirror_platform"] = json!(mirror.platform);
    document["mirror_url"] = json!(mirror.mirror_url);
    document["mirror_format"] = json!(mirror.format);
    if !mirror.attempts.is_empty() {
        document["mirror_attempts"] = json!(mirror.attempts);
    }
    if let Some(meta) = document.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.insert("mirror_routed".to_owned(), json!(true));
        meta.insert("mirror_id".to_owned(), json!(mirror.mirror_id));
        meta.insert("mirror_platform".to_owned(), json!(mirror.platform));
        meta.insert("mirror_url".to_owned(), json!(mirror.mirror_url));
    }
}

pub(super) fn resolve_mirror_router(
    options: &RequestOptions,
) -> Result<Option<std::sync::Arc<rustscrapling_fetch::MirrorRouter>>, String> {
    if options.no_mirror {
        return Ok(None);
    }
    if let Some(path) = &options.mirror_config {
        let router = rustscrapling_fetch::MirrorRouter::from_toml_file(path).map_err(|msg| {
            error(
                "invalid_arguments",
                &msg,
                "Check the --mirror-config TOML file path and syntax",
            )
        })?;
        return Ok(Some(std::sync::Arc::new(router)));
    }
    if let Some(router) = rustscrapling_fetch::MirrorRouter::from_env().map_err(|msg| {
        error(
            "invalid_arguments",
            &msg,
            "Check RUSTSCRAPLING_MIRROR_CONFIG TOML file path and syntax",
        )
    })? {
        return Ok(Some(std::sync::Arc::new(router)));
    }
    if options.mirror {
        return Ok(Some(std::sync::Arc::new(
            rustscrapling_fetch::MirrorRouter::default(),
        )));
    }
    Ok(None)
}

pub(super) fn resolve_distill_store(
    options: &RequestOptions,
) -> Option<std::sync::Arc<rustscrapling_fetch::DistillStore>> {
    if options.no_distill {
        return None;
    }
    let store = match &options.distill_dir {
        Some(dir) => rustscrapling_fetch::DistillStore::new(dir.clone()),
        None => rustscrapling_fetch::DistillStore::open_default(),
    };
    if options.distill_dir.is_some()
        || std::env::var_os(rustscrapling_fetch::DISTILL_DIR_ENV).is_some()
        || store.dir().exists()
    {
        Some(std::sync::Arc::new(store))
    } else {
        None
    }
}

pub(super) fn resolve_adapter_store(
    options: &RequestOptions,
) -> Option<std::sync::Arc<rustscrapling_fetch::AdapterStore>> {
    if options.no_adapter {
        return None;
    }
    let store = match &options.adapter_dir {
        Some(dir) => rustscrapling_fetch::AdapterStore::new(dir.clone()),
        None => rustscrapling_fetch::AdapterStore::open_default(),
    };
    if options.adapter_dir.is_some()
        || std::env::var_os(rustscrapling_fetch::ADAPTER_DIR_ENV).is_some()
        || store.dir().exists()
    {
        Some(std::sync::Arc::new(store))
    } else {
        None
    }
}

pub(crate) fn archive_header_line(document: &Value) -> Option<String> {
    if document.get("archived").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let source = document
        .get("archive_source")
        .and_then(Value::as_str)
        .unwrap_or("wayback");
    let date = document
        .get("archive_date")
        .and_then(Value::as_str)
        .or_else(|| {
            document
                .get("archive_timestamp")
                .and_then(Value::as_str)
                .map(|ts| ts.get(..10).unwrap_or(ts))
        })
        .unwrap_or("unknown");
    match document.get("archive_url").and_then(Value::as_str) {
        Some(url) if !url.is_empty() => Some(format!("[archived: {date} | {source}] {url}")),
        _ => Some(format!("[archived: {date} | {source}]")),
    }
}

pub(super) fn resolve_persona(
    options: &RequestOptions,
    fallback_persona: Option<&str>,
) -> Result<Option<(Persona, PersonaAuditReport)>, String> {
    let Some(spec) = options
        .persona
        .as_deref()
        .or(fallback_persona)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let base = Persona::load(spec).map_err(|e| {
        error(
            "invalid_arguments",
            &e.to_string(),
            "Run `rscr persona list` to see available presets, or pass a valid persona JSON file",
        )
    })?;
    let persona = base.with_overrides(
        options.impersonate.as_deref(),
        options.timezone.as_deref(),
        options.locale.as_deref(),
        options.accept_language.as_deref(),
    );
    let audit = persona.audit();
    for issue in &audit.issues {
        eprintln!(
            "WARNING: persona '{}' [{}]: {} ({})",
            persona.id, issue.code, issue.message, issue.hint
        );
    }
    Ok(Some((persona, audit)))
}

#[cfg(test)]
pub(super) fn resolve_fingerprint(options: &RequestOptions) -> FingerprintProfile {
    resolve_fingerprint_with_persona(options, None)
}

pub(super) fn resolve_fingerprint_with_persona(
    options: &RequestOptions,
    persona: Option<&Persona>,
) -> FingerprintProfile {
    if let Some(p) = persona {
        return p.to_fingerprint_profile();
    }
    let overrides = FingerprintOverrides {
        timezone: options.timezone.clone(),
        locale: options.locale.clone(),
        accept_language: options.accept_language.clone(),
        geoip_db_path: options.geoip_db.clone(),
    };
    let proxy = if options.direct {
        None
    } else {
        options.proxy.as_deref()
    };
    FingerprintProfile::resolve(proxy, &overrides)
}

/// Only emit CDP geo-locale emulation overrides (`Emulation.setTimezoneOverride`,
/// `Emulation.setLocaleOverride`, `Accept-Language`) when the caller requested a
/// proxy, persona, or explicit fingerprint override (#261). For unproxied default runs,
/// leaving `BrowserLaneOptions::fingerprint` as `None` (matching `daemon.rs`)
/// lets Chrome keep its native OS timezone/locale consistently across the main
/// frame, cross-origin Turnstile OOPIFs, and Workers.
#[cfg(test)]
pub(super) fn browser_lane_fingerprint(
    options: &RequestOptions,
    fingerprint: &FingerprintProfile,
) -> Option<FingerprintProfile> {
    browser_lane_fingerprint_with_persona(options, false, fingerprint)
}

pub(super) fn browser_lane_fingerprint_with_persona(
    options: &RequestOptions,
    persona_active: bool,
    fingerprint: &FingerprintProfile,
) -> Option<FingerprintProfile> {
    let has_override = (!options.direct && options.proxy.is_some())
        || options.persona.is_some()
        || persona_active
        || options.timezone.is_some()
        || options.locale.is_some()
        || options.accept_language.is_some()
        || options.geoip_db.is_some();
    has_override.then(|| fingerprint.clone())
}

/// Prepend a resolved persona's deterministic `browser_init_script()` before any
/// caller-supplied `--init-script` so navigator/screen overrides run first (#310).
pub(super) fn compose_browser_init_script(
    persona: Option<&Persona>,
    user_script: Option<InitScript>,
) -> Option<InitScript> {
    match (persona, user_script) {
        (Some(p), Some(user)) => Some(InitScript::from_source(format!(
            "{}\n{}",
            p.browser_init_script(),
            user.source()
        ))),
        (Some(p), None) => Some(InitScript::from_source(p.browser_init_script())),
        (None, user) => user,
    }
}

/// Validate `--init-script` before a browser is started, so a bad path is an
/// argument error rather than a browser error (upstream
/// `PlaywrightConfig.__post_init__` validates the same way).
pub(super) fn browser_init_script(options: &RequestOptions) -> Result<Option<InitScript>, String> {
    let Some(path) = &options.init_script else {
        return Ok(None);
    };
    InitScript::from_path(path).map(Some).map_err(|refusal| {
        error(
            "invalid_arguments",
            &refusal.to_string(),
            "Pass `--init-script` an absolute path to a readable JavaScript file",
        )
    })
}

/// A browser-tier option has no meaning on an HTTP-only command; refusing it is
/// better than returning a page the caller thinks was scripted.
pub(crate) fn refuse_browser_only_options(options: &RequestOptions) -> Result<(), String> {
    if options.init_script.is_some() {
        return Err(error(
            "invalid_arguments",
            "--init-script needs a browser tier",
            "Use `rustscrapling fetch`, `rustscrapling stealth` or `rustscrapling auto`",
        ));
    }
    if options.network_idle || options.wait.is_some() || options.wait_selector.is_some() {
        return Err(error(
            "invalid_arguments",
            "--network-idle, --wait, and --wait-selector need a browser tier",
            "Use `rustscrapling fetch`, `rustscrapling stealth` or `rustscrapling auto`",
        ));
    }
    if options.unfold {
        return Err(error(
            "invalid_arguments",
            "--unfold needs a browser tier",
            "Use `rustscrapling fetch`, `rustscrapling stealth` or `rustscrapling auto`",
        ));
    }
    Ok(())
}

pub(super) fn transport_options(args: &RequestOptions) -> HttpOptions {
    transport_options_with_persona(args, None)
}

pub(super) fn transport_options_with_persona(
    args: &RequestOptions,
    persona: Option<&Persona>,
) -> HttpOptions {
    let total = Duration::from_secs(args.timeout);
    let mut options = HttpOptions {
        proxy: args.proxy.clone(),
        retries: args.retries,
        timeout: total,
        read_timeout: total,
        connect_timeout: total.min(Duration::from_secs(30)),
        http3_probe_timeout: Duration::from_secs(2).min(total),
        follow_redirects: !args.no_redirects && args.vault_profile.is_none(),
        protocol: if args.http3 {
            Protocol::Http3Preferred
        } else {
            Protocol::Auto
        },
        ca_bundle: args.ca_bundle.clone(),
        direct: args.direct,
        ..HttpOptions::default()
    };
    if let Some(p) = persona {
        options.impersonate = Some(p.impersonate_profile().to_owned());
    } else if let Some(profile) = &args.impersonate {
        options.impersonate = Some(profile.clone());
    }
    crate::policy::guard_http(&mut options);
    options
}

pub(super) fn error(kind: &str, description: &str, hint: &str) -> String {
    failure(kind, description, hint, None, None, &[], None)
}

pub(super) fn failure(
    kind: &str,
    description: &str,
    hint: &str,
    status: Option<u16>,
    final_url: Option<&str>,
    attempts: &[rustscrapling_fetch::TierAttempt],
    deadline: Option<&str>,
) -> String {
    let mut document = json!({ "schema_version": 1, "error": {
        "kind": kind, "message": description, "hint": hint
    }});
    if let Some(status) = status {
        document["error"]["status"] = json!(status);
    }
    if let Some(final_url) = final_url {
        document["error"]["final_url"] = json!(final_url);
    }
    if !attempts.is_empty() {
        document["error"]["attempts"] = json!(attempts);
    }
    if let Some(deadline) = deadline {
        document["error"]["deadline"] = json!(deadline);
    }
    document.to_string()
}

/// Returns `true` when an explicit `--proxy` or an environment proxy variable
/// is active for this request (i.e. `--direct` was not passed) (#285).
pub(crate) fn has_effective_proxy(options: &RequestOptions) -> bool {
    if options.direct {
        return false;
    }
    if options
        .proxy
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty())
    {
        return true;
    }
    const PROXY_ENV_VARS: &[&str] = &[
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    PROXY_ENV_VARS
        .iter()
        .any(|var| std::env::var(var).is_ok_and(|v| !v.trim().is_empty()))
}

/// Compute the adaptive HTTP-tier budget for `rscr auto` (#285).
///
/// Compared to the baseline 1/3 split (10 s out of 30 s), heavy domestic news
/// portals and proxied egress environments need more HTTP headroom before
/// escalating to a browser:
/// - Unproxied: 1/2 of total timeout, capped at 15 s (15 s HTTP + 15 s browser
///   at default `--timeout 30`).
/// - Proxy egress active: 3/5 of total timeout, capped at 20 s (18 s HTTP +
///   12 s browser at default `--timeout 30`), still reserving browser headroom.
pub(crate) fn auto_cli_http_tier_budget(overall: Duration, proxy_active: bool) -> Duration {
    let (share, cap) = if proxy_active {
        (overall.saturating_mul(3) / 5, Duration::from_secs(20))
    } else {
        (overall / 2, rustscrapling_fetch::AUTO_HTTP_TIER_CAP)
    };
    let bounded = share.min(cap).min(overall);
    if bounded.is_zero() && !overall.is_zero() {
        Duration::from_millis(1)
    } else {
        bounded
    }
}

pub(crate) fn timeout_hint(proxy_active: bool) -> &'static str {
    if proxy_active {
        "Increase --timeout (proxy egress detected; try a larger --timeout or --direct if the proxy is slow)"
    } else {
        "Increase --timeout or retry later"
    }
}

pub(super) fn over_budget(options: &RequestOptions) -> String {
    failure(
        FetchErrorKind::Timeout.as_str(),
        &format!(
            "The acquisition did not finish within --timeout {}s",
            options.timeout
        ),
        timeout_hint(has_effective_proxy(options)),
        None,
        None,
        &[],
        Some(rustscrapling_fetch::DEADLINE_OVERALL),
    )
}

pub(crate) fn fetch_error_with_proxy_context(mut err: FetchError, proxy_active: bool) -> String {
    if err.kind == FetchErrorKind::Timeout && proxy_active {
        err.hint = timeout_hint(true).to_string();
    }
    fetch_error(err)
}

pub(crate) fn fetch_error(err: FetchError) -> String {
    let mut document = json!({ "schema_version": 1, "error": {
        "kind": err.kind.as_str(),
        "message": err.message,
        "hint": err.hint,
    }});
    if let Some(status) = err.status {
        document["error"]["status"] = json!(status);
    }
    if let Some(final_url) = err.final_url.as_deref() {
        document["error"]["final_url"] = json!(final_url);
    }
    if !err.attempts.is_empty() {
        document["error"]["attempts"] = json!(err.attempts);
    }
    if let Some(vendor) = err.waf_vendor {
        document["error"]["waf_vendor"] = json!(vendor.as_str());
    }
    if let Some(retry_after_s) = err.retry_after_s {
        document["error"]["retry_after_s"] = json!(retry_after_s);
    }
    if let Some(deadline) = err.deadline.as_deref() {
        document["error"]["deadline"] = json!(deadline);
    }
    if let Some(excerpt) = err.body_excerpt.as_deref() {
        document["error"]["body_excerpt"] = json!(excerpt);
    }
    document.to_string()
}

pub(super) fn pdf_cli_error(err: PdfError) -> String {
    match err {
        PdfError::Encrypted => error(
            FetchErrorKind::PdfEncrypted.as_str(),
            "PDF is encrypted and cannot be extracted without decryption",
            "Provide an unencrypted PDF or download the raw bytes directly",
        ),
        PdfError::ImageOnly { page_count } => error(
            FetchErrorKind::PdfImageOnly.as_str(),
            &format!(
                "PDF contains no extractable text ({page_count} page(s); likely scanned or image-only)"
            ),
            "Run OCR on the PDF or inspect the source document",
        ),
        PdfError::TooLarge { size, max_bytes } => error(
            FetchErrorKind::BodyTooLarge.as_str(),
            &format!("PDF size ({size} bytes) exceeds extraction limit ({max_bytes} bytes)"),
            "Increase the PDF size cap or inspect the raw file directly",
        ),
        PdfError::Invalid(reason) => error(
            FetchErrorKind::UnsupportedContent.as_str(),
            &format!("PDF extraction failed: {reason}"),
            "Verify the PDF is valid or inspect the input file",
        ),
    }
}
