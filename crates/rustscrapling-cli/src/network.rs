//! CLI HTTP acquisition and structured content output (Plan 6.1, 7.1).
//! Browser/auto commands use the separate fetch policy when it is connected;
//! this module never reports an unattempted browser or HTTP/3 connection.

use std::path::PathBuf;
use std::time::Duration;

use crate::browser_adapter::BrowserLane;
use crate::daemon;
use clap::{Args, ValueEnum};

use rustscrapling_browser::InitScript;
use rustscrapling_daemon::{
    DaemonClient, FetchRequest as DaemonFetchRequest, FetchResult as DaemonFetchResult,
    FetchTier as DaemonTier,
};
use rustscrapling_extract::{
    extract, extract_pdf_page, is_pdf, BinaryInfo, ExtractOptions, ExtractedPage, PdfError,
    PdfExtractOptions,
};
use rustscrapling_fetch::{
    is_interstitial, ContentInput, DecodedContent, FetchError, FetchErrorKind,
    FetchOptions as FetchPolicy, FetchTier, Fetcher, FingerprintOverrides, FingerprintProfile,
    Persona, PersonaAuditReport,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest, Protocol};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum OutputFormat {
    Json,
    #[value(alias = "jsonl")]
    Ndjson,
    Md,
    Text,
    Html,
    Csv,
}

#[derive(Clone, Debug, Args)]
pub struct RequestOptions {
    /// Response format (JSON by default).
    #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
    pub format: OutputFormat,
    /// Save the entire response to a file, leaving only a JSON receipt on stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Maximum number of Unicode characters printed to stdout.
    #[arg(long)]
    pub max_chars: Option<usize>,
    /// Filter extracted content to matching passages (with heading context) and rank JSON paragraphs.
    #[arg(long)]
    pub query: Option<String>,
    /// Browser emulation profile, e.g. chrome_147.
    #[arg(long)]
    pub impersonate: Option<String>,
    /// Explicit HTTP(S)/SOCKS proxy URL.
    #[arg(long)]
    pub proxy: Option<String>,
    /// Requests beyond the first try, when safe to retry.
    #[arg(long, default_value_t = 2)]
    pub retries: u32,
    /// Total timeout in seconds.
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,
    /// Try HTTP/3 first, falling back when it fails.
    #[arg(long)]
    pub http3: bool,
    /// Do not follow HTTP redirect responses.
    #[arg(long)]
    pub no_redirects: bool,
    /// Disable environment proxy lookup and all explicit proxies.
    #[arg(long, conflicts_with = "proxy")]
    pub direct: bool,
    /// Custom PEM certificate authority bundle; TLS verification stays on.
    #[arg(long)]
    pub ca_bundle: Option<PathBuf>,
    /// Request body for POST, PUT and other HTTP methods.
    #[arg(long)]
    pub data: Option<String>,
    /// Chrome/Chromium executable. A private temporary profile is created.
    #[arg(long, conflicts_with = "obscura_path")]
    pub chrome_path: Option<PathBuf>,
    /// Obscura executable. `obscura serve --stealth` is started on a private
    /// loopback port for this run and stopped afterwards.
    #[arg(long)]
    pub obscura_path: Option<PathBuf>,
    /// Attach to an existing browser-level CDP websocket (ws://.../devtools/browser/...).
    #[arg(long)]
    pub cdp_url: Option<String>,
    /// JavaScript file run in every page this run creates, before the page's
    /// own scripts (upstream `init_script`). An absolute path; read once, so a
    /// file that changes later does not change this run.
    #[arg(long, value_name = "PATH")]
    pub init_script: Option<PathBuf>,
    /// Wait for network idle after page load in browser tiers (auto/fetch/stealth).
    #[arg(long)]
    pub network_idle: bool,
    /// Additional wait in milliseconds after page load in browser tiers.
    #[arg(long, value_name = "MS")]
    pub wait: Option<u64>,
    /// Wait for a CSS selector to become visible in browser tiers.
    #[arg(long, value_name = "CSS")]
    pub wait_selector: Option<String>,
    /// Non-destructively unfold closed <details>, aria-expanded accordions, [role="tab"] panels, and safe "Show more" controls in browser tiers.
    #[arg(long)]
    pub unfold: bool,
    /// Launch Chrome with `--no-sandbox` (unsafe; only for root or containers without a usable sandbox).
    #[arg(long)]
    pub chrome_no_sandbox: bool,
    /// Override IANA timezone ID (e.g. Asia/Tokyo, America/New_York) across HTTP and browser tiers.
    #[arg(long, value_name = "IANA_TZ")]
    pub timezone: Option<String>,
    /// Override BCP 47 locale (e.g. ja-JP, en-US) across HTTP and browser tiers.
    #[arg(long, value_name = "BCP47")]
    pub locale: Option<String>,
    /// Override HTTP Accept-Language header (and browser navigator.languages).
    #[arg(long, value_name = "VALUE")]
    pub accept_language: Option<String>,
    /// Local offline GeoIP CSV database path (overrides RUSTSCRAPLING_GEOIP_DB).
    #[arg(long, value_name = "PATH")]
    pub geoip_db: Option<PathBuf>,
    /// Probe `<origin>/llms.txt` and `<origin>/llms-full.txt` first (Rung -1), falling back to the target URL.
    #[arg(long)]
    pub llms_txt: bool,
    /// Consistent cross-layer persona preset name (e.g. chrome_mac_ja, firefox_linux_en) or JSON file path.
    #[arg(long, value_name = "NAME")]
    pub persona: Option<String>,
    /// Fall back to the latest Wayback Machine 200 snapshot on 404, 410, DNS failure, or connection refused.
    #[arg(long)]
    pub archive_fallback: bool,
    /// Proactively warm up the session with bounded same-origin read-only hops (max 3) before fetching the target.
    #[arg(long)]
    pub warmup: bool,
    /// Route supported platform URLs (X, Reddit, HN, arXiv, GitHub) through login-free public mirrors and native APIs.
    #[arg(long, conflicts_with = "no_mirror")]
    pub mirror: bool,
    /// Disable public mirror and native endpoint routing even when RUSTSCRAPLING_MIRROR_CONFIG is set.
    #[arg(long, conflicts_with = "mirror")]
    pub no_mirror: bool,
    /// Custom TOML mirror router configuration file (overrides built-in mirror URLs, priorities, and rules).
    #[arg(long, value_name = "PATH", conflicts_with = "no_mirror")]
    pub mirror_config: Option<PathBuf>,
    /// Authenticate with a Read-Only Auth Vault profile (GET/HEAD only, domain-scoped, zero secret exposure).
    #[arg(long, value_name = "PROFILE")]
    pub vault_profile: Option<String>,
    /// Path to the encrypted Auth Vault file (overrides RUSTSCRAPLING_VAULT_PATH).
    #[arg(long = "vault", value_name = "PATH")]
    pub vault_path: Option<PathBuf>,
    /// Disable automatic Ladder Rung 0 Distilled API replay even when a stored playbook matches.
    #[arg(long)]
    pub no_distill: bool,
    /// Override the Auto-API Distiller playbook store directory (default: RUSTSCRAPLING_DISTILL_DIR).
    #[arg(long, value_name = "DIR")]
    pub distill_dir: Option<PathBuf>,
    /// Disable automatic HAR-to-API site adapter execution even when a stored adapter matches.
    #[arg(long)]
    pub no_adapter: bool,
    /// Override the HAR-to-API site adapter store directory (default: RUSTSCRAPLING_ADAPTER_DIR).
    #[arg(long, value_name = "DIR")]
    pub adapter_dir: Option<PathBuf>,
    /// Opt-in Local Research Brain: auto-index the fetched document into the local BM25 store (default: off).
    #[arg(long)]
    pub use_brain: bool,
    /// Local Research Brain storage directory (overrides RUSTSCRAPLING_BRAIN_DIR).
    #[arg(long, value_name = "DIR")]
    pub brain_dir: Option<PathBuf>,
    /// Freshness TTL in seconds for entries indexed into the Local Research Brain.
    #[arg(long, value_name = "SECS")]
    pub brain_ttl: Option<u64>,
    #[command(flatten)]
    pub limitbreak: crate::limitbreak::LimitBreakArgs,
    #[command(flatten)]
    pub output_controls: crate::output_controls::OutputControlArgs,
}

fn should_negotiate_markdown(options: &RequestOptions, default_markdown_intent: bool) -> bool {
    !matches!(options.format, OutputFormat::Html)
        && (default_markdown_intent
            || matches!(options.format, OutputFormat::Md)
            || options.llms_txt)
}

fn attach_native_markdown_metadata(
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

fn attach_archive_metadata(
    document: &mut Value,
    archive: Option<&rustscrapling_fetch::ArchiveMetadata>,
) {
    let Some(archive) = archive else {
        return;
    };
    attach_archive_metadata_fields(document, archive);
}

fn attach_archive_metadata_fields(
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

fn attach_mirror_metadata(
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

fn resolve_mirror_router(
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

fn resolve_distill_store(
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

fn resolve_adapter_store(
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

fn resolve_persona(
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
fn resolve_fingerprint(options: &RequestOptions) -> FingerprintProfile {
    resolve_fingerprint_with_persona(options, None)
}

fn resolve_fingerprint_with_persona(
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
fn browser_lane_fingerprint(
    options: &RequestOptions,
    fingerprint: &FingerprintProfile,
) -> Option<FingerprintProfile> {
    browser_lane_fingerprint_with_persona(options, false, fingerprint)
}

fn browser_lane_fingerprint_with_persona(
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
fn compose_browser_init_script(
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
fn browser_init_script(options: &RequestOptions) -> Result<Option<InitScript>, String> {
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

fn transport_options(args: &RequestOptions) -> HttpOptions {
    transport_options_with_persona(args, None)
}

fn transport_options_with_persona(args: &RequestOptions, persona: Option<&Persona>) -> HttpOptions {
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

fn error(kind: &str, description: &str, hint: &str) -> String {
    failure(kind, description, hint, None, None, &[], None)
}

fn failure(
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

fn over_budget(options: &RequestOptions) -> String {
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

/// Single shared content-defect and extraction gate used by all acquisition
/// commands (`get`, `fetch`, `auto`, `scrape`) BEFORE formatting output, so
/// exit codes and error kinds never diverge by `--format`.
pub(crate) fn validate_and_extract(
    input: ContentInput<'_>,
    query: Option<&str>,
) -> Result<DecodedContent, String> {
    input.extract(query).map_err(fetch_error)
}

/// Shared content-defect gate for `extract`, applied BEFORE writing the output
/// file regardless of extension (`.html`, `.md`, `.txt`).
pub(crate) fn validate_extracted_content(
    method: &str,
    status: u16,
    text: &str,
    format: &str,
    tier: FetchTier,
    url: &str,
    has_css_selector: bool,
) -> Result<(), String> {
    let content_type = if format == "html" {
        "text/html; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    };
    let headers = vec![("Content-Type".to_owned(), content_type.to_owned())];
    let mut input =
        ContentInput::new(status, &headers, text.as_bytes(), tier, url).with_method(method);
    if has_css_selector && text.trim().is_empty() {
        input = input.allow_empty_body();
    }
    if let Some(err) = input.defect() {
        return Err(fetch_error(err));
    }
    if format != "html" && is_interstitial(text) {
        return Err(fetch_error(
            FetchError::new(
                FetchErrorKind::Blocked,
                "Source returned a bot check instead of the page",
                "Inspect the source response and its declared encoding",
            )
            .with_status(status),
        ));
    }
    Ok(())
}

/// Do not silently ignore transport/profile options that the daemon cannot
/// represent in its typed request. In those cases use the direct acquisition
/// path, preserving the request's documented semantics.
pub(crate) fn daemon_compatible(options: &RequestOptions) -> bool {
    !options.direct
        && options.proxy.is_none()
        && options.impersonate.is_none()
        && options.retries == 2
        && options.timeout == 30
        && !options.http3
        && !options.no_redirects
        && options.ca_bundle.is_none()
        && options.chrome_path.is_none()
        && options.obscura_path.is_none()
        && options.cdp_url.is_none()
        && options.data.is_none()
        // The daemon owns its browser, so per-command script or wait overrides
        // cannot travel in its typed request: use the direct path instead.
        && options.init_script.is_none()
        && !options.network_idle
        && options.wait.is_none()
        && options.wait_selector.is_none()
        && !options.unfold
        && !options.chrome_no_sandbox
        && options.timezone.is_none()
        && options.locale.is_none()
        && options.accept_language.is_none()
        && options.geoip_db.is_none()
        && !options.no_distill
        && options.distill_dir.is_none()
        && std::env::var_os(rustscrapling_fetch::DISTILL_DIR_ENV).is_none()
        && !options.no_adapter
        && options.adapter_dir.is_none()
        && std::env::var_os(rustscrapling_fetch::ADAPTER_DIR_ENV).is_none()
        && options.persona.is_none()
        && !options.llms_txt
        && !options.archive_fallback
        && !options.warmup
        && !options.mirror
        && !options.no_mirror
        && options.mirror_config.is_none()
        && std::env::var_os(rustscrapling_fetch::MIRROR_CONFIG_ENV).is_none()
        && options.vault_profile.is_none()
}

async fn request_via_daemon(
    url: &str,
    options: &RequestOptions,
    tier: DaemonTier,
    limitbreak: Option<&rustscrapling_fetch::LimitBreakRuntime>,
) -> Result<Option<DaemonFetchResult>, String> {
    if !daemon_compatible(options) {
        return Ok(None);
    }
    let state = daemon::state_file();
    let Some(client) = DaemonClient::discover(&state)
        .await
        .map_err(|e| daemon::typed_error(&e))?
    else {
        return Ok(None);
    };
    let status = client.status().await.map_err(|e| daemon::typed_error(&e))?;
    // A daemon started without RUSTSCRAPLING_PUBLIC_ONLY would fetch what
    // this process must refuse; the request is fetched here instead (D-042).
    if crate::policy::public_only() && !status.public_only {
        return Ok(None);
    }
    // Never silently mix a LimitBreak-enabled daemon with a disabled CLI call,
    // or serve a different LimitBreak profile than the caller requested (D-060).
    let expected_lb = crate::limitbreak::daemon_info(limitbreak);
    if status.limitbreak != expected_lb {
        return Ok(None);
    }
    let mut request = DaemonFetchRequest::get(url);
    request.tier = tier;
    client
        .fetch(request)
        .await
        .map(Some)
        .map_err(|e| daemon::typed_error(&e))
}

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
    let decoded = validate_and_extract(
        ContentInput::from(&response).with_method(method),
        options.query.as_deref(),
    )
    .map_err(|err| match &vault_auth {
        Some(va) => va.redact_text(&err),
        None => err,
    })?;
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
    let decoded = validate_and_extract(ContentInput::from(&response), options.query.as_deref())
        .map_err(|err| match &vault_auth {
            Some(va) => va.redact_text(&err),
            None => err,
        })?;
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
    });
    if options.output_controls.tables {
        inject_extracted_tables(&mut document, &raw, None)?;
    }
    if options.output_controls.charts {
        inject_extracted_charts(&mut document, &raw)?;
    }
    emit_output(document, options, Some(&parsed), None)
}

fn pdf_cli_error(err: PdfError) -> String {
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

fn response_document(
    response: &rustscrapling_http::HttpResponse,
    decoded: &str,
    extracted: Option<&ExtractedPage>,
    binary: Option<&BinaryInfo>,
) -> Value {
    let content = if binary.is_some() {
        json!({ "text": "", "markdown": "", "html": "" })
    } else {
        extracted
            .map(|page| {
                json!({
                    "text": page.text, "markdown": page.markdown, "html": page.html,
                })
            })
            .unwrap_or_else(|| json!({ "text": decoded, "markdown": decoded, "html": decoded }))
    };
    let metadata = if let Some(info) = binary {
        json!({
            "content_type": info.content_type,
            "bytes": info.bytes,
        })
    } else {
        extracted
            .map(|page| json!(page.metadata))
            .unwrap_or_else(|| json!({}))
    };
    let extraction = extracted
        .map(|page| json!(page.stats))
        .unwrap_or_else(|| json!(null));
    let headings = extracted
        .map(|page| json!(page.headings))
        .unwrap_or_else(|| json!([]));
    let paragraphs = extracted
        .map(|page| json!(page.paragraphs))
        .unwrap_or_else(|| json!([]));
    json!({
        "schema_version": 1,
        "url": response.final_url,
        "status": response.status,
        "tier": "http",
        "protocol": response.http_version,
        "http3_attempted": response.http3_attempted,
        "attempts": response.attempts,
        "headers": response.headers,
        "metadata": metadata,
        "extraction": extraction,
        "headings": headings,
        "paragraphs": paragraphs,
        "content": content,
        "truncated": false,
    })
}

fn try_format_search_json_as_markdown(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.contains("\"results\"") {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let results = val.get("results")?.as_array()?;
    if results.is_empty() {
        return None;
    }
    let has_search_shape = results.iter().take(3).any(|r| {
        r.get("url").and_then(Value::as_str).is_some()
            && r.get("title").and_then(Value::as_str).is_some()
    });
    if !has_search_shape {
        return None;
    }
    let query = val
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut out = String::new();
    if !query.is_empty() {
        out.push_str(&format!(
            "# Search: {query} ({} results)\n\n",
            results.len()
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut idx = 0usize;
    for item in results {
        let Some(url) = item.get("url").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if url.is_empty() || !seen.insert(url.to_owned()) {
            continue;
        }
        idx += 1;
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| url.to_owned());
        let snippet = item
            .get("content")
            .or_else(|| item.get("snippet"))
            .and_then(Value::as_str)
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        if snippet.is_empty() {
            out.push_str(&format!("{idx}. [{title}]({url})\n"));
        } else {
            let mut chars = snippet.chars();
            let short: String = chars.by_ref().take(160).collect();
            let suffix = if chars.next().is_some() { "..." } else { "" };
            out.push_str(&format!("{idx}. [{title}]({url}) — {short}{suffix}\n"));
        }
        if idx >= 20 {
            break;
        }
    }
    if idx == 0 {
        return None;
    }
    Some(out.trim_end().to_owned())
}

fn format_document(document: &Value, format: OutputFormat) -> Result<String, String> {
    let formatted = match format {
        OutputFormat::Json | OutputFormat::Ndjson => document.to_string(),
        OutputFormat::Md => {
            let raw = document
                .pointer("/content/markdown")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let body = try_format_search_json_as_markdown(raw).unwrap_or_else(|| raw.to_owned());
            match archive_header_line(document) {
                Some(header) if !body.is_empty() => format!("{header}\n\n{body}"),
                Some(header) => header,
                None => body,
            }
        }
        OutputFormat::Text => {
            let body = document
                .pointer("/content/text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match archive_header_line(document) {
                Some(header) if !body.is_empty() => format!("{header}\n\n{body}"),
                Some(header) => header,
                None => body,
            }
        }
        OutputFormat::Html => document
            .pointer("/content/html")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        OutputFormat::Csv => {
            if document.get("charts").is_some() {
                let charts: Vec<rustscrapling_extract::ExtractedChart> = document
                    .get("charts")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                rustscrapling_extract::render_charts_csv(&charts)
            } else {
                let tables: Vec<rustscrapling_extract::ExtractedTable> = document
                    .get("tables")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                rustscrapling_extract::render_tables_csv(&tables)
            }
        }
    };
    Ok(format!("{formatted}\n"))
}

/// Extract deduplicated absolute `http(s)://` links from the full fetched HTML
/// (including `<nav>` sidebars / TOCs stripped by main-content extraction) when
/// a caller explicitly asks for `--fields links`.
fn inject_page_links(document: &mut Value, raw_body: &[u8]) {
    let base_url = document
        .get("url")
        .and_then(Value::as_str)
        .and_then(|u| url::Url::parse(u).ok());
    let html = String::from_utf8_lossy(raw_body);
    let mut links: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rest = html.as_ref();
    while let Some(pos) = rest.find("href=") {
        rest = &rest[pos + 5..];
        let quote = match rest.bytes().next() {
            Some(b'"') => '"',
            Some(b'\'') => '\'',
            _ => continue,
        };
        rest = &rest[1..];
        let Some(end) = rest.find(quote) else {
            break;
        };
        let raw_href = rest[..end].trim();
        rest = &rest[end + 1..];
        if raw_href.is_empty()
            || raw_href.starts_with('#')
            || raw_href.starts_with("javascript:")
            || raw_href.starts_with("mailto:")
            || raw_href.starts_with("data:")
        {
            continue;
        }
        let resolved = match (&base_url, url::Url::parse(raw_href)) {
            (_, Ok(mut abs)) => {
                abs.set_fragment(None);
                abs
            }
            (Some(base), Err(_)) => match base.join(raw_href) {
                Ok(mut abs) => {
                    abs.set_fragment(None);
                    abs
                }
                Err(_) => continue,
            },
            (None, Err(_)) => continue,
        };
        if !matches!(resolved.scheme(), "http" | "https") {
            continue;
        }
        let path_lower = resolved.path().to_ascii_lowercase();
        if [
            ".css", ".js", ".mjs", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".ico", ".webp",
            ".woff", ".woff2", ".ttf", ".eot", ".map",
        ]
        .iter()
        .any(|ext| path_lower.ends_with(ext))
        {
            continue;
        }
        let s = resolved.to_string();
        if seen.insert(s.clone()) {
            links.push(s);
            if links.len() >= 250 {
                break;
            }
        }
    }
    // Capture embedded TOC iframes (e.g. mdBook `<iframe src="../toc.html">`)
    let mut iframe_rest = html.as_ref();
    while let Some(pos) = iframe_rest.find("<iframe") {
        iframe_rest = &iframe_rest[pos + 7..];
        let Some(tag_end) = iframe_rest.find('>') else {
            break;
        };
        let tag_attrs = &iframe_rest[..tag_end];
        iframe_rest = &iframe_rest[tag_end + 1..];
        if let Some(src_pos) = tag_attrs.find("src=") {
            let after = &tag_attrs[src_pos + 4..];
            let quote = match after.bytes().next() {
                Some(b'"') => '"',
                Some(b'\'') => '\'',
                _ => continue,
            };
            let after = &after[1..];
            if let Some(end) = after.find(quote) {
                let raw_src = after[..end].trim();
                if let Some(resolved) = base_url
                    .as_ref()
                    .and_then(|b| b.join(raw_src).ok())
                    .or_else(|| url::Url::parse(raw_src).ok())
                {
                    if matches!(resolved.scheme(), "http" | "https") {
                        let s = resolved.to_string();
                        if seen.insert(s.clone()) && links.len() < 250 {
                            links.push(s);
                        }
                    }
                }
            }
        }
    }
    // Keep same-origin content/TOC links ahead of print/edit utility URLs so
    // `--max-chars` trimming preserves the most actionable navigation links.
    let mut primary = Vec::with_capacity(links.len());
    let mut utility = Vec::new();
    for link in links {
        let lower = link.to_ascii_lowercase();
        if lower.ends_with("/print.html") || lower.contains("/edit/") {
            utility.push(link);
        } else {
            primary.push(link);
        }
    }
    primary.extend(utility);
    document["links"] = json!(primary);
}

fn inject_extracted_tables(
    document: &mut Value,
    raw_body: &[u8],
    content_type: Option<&str>,
) -> Result<(), String> {
    let extracted = if is_pdf(content_type, raw_body) {
        rustscrapling_extract::extract_tables_from_pdf(raw_body, PdfExtractOptions::default())
            .map_err(pdf_cli_error)?
    } else {
        let url_hint = document
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (html, _) = rustscrapling_http::decode_body_owned(&[], raw_body.to_vec(), url_hint);
        rustscrapling_extract::extract_tables_from_html(&html)
            .map_err(|msg| error("parse", &msg, "Inspect the input HTML"))?
    };
    document["table_count"] = json!(extracted.total_tables);
    document["total_rows"] = json!(extracted.total_rows);
    document["tables"] = serde_json::to_value(&extracted.tables).unwrap_or_else(|_| json!([]));
    Ok(())
}

fn inject_extracted_charts(document: &mut Value, raw_body: &[u8]) -> Result<(), String> {
    let url_hint = document
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (html, _) = rustscrapling_http::decode_body_owned(&[], raw_body.to_vec(), url_hint);
    let extracted = rustscrapling_extract::extract_charts_from_html(&html)
        .map_err(|msg| error("parse", &msg, "Inspect the input HTML"))?;
    document["chart_count"] = json!(extracted.total_charts);
    document["total_series"] = json!(extracted.total_series);
    document["total_points"] = json!(extracted.total_points);
    document["charts"] = serde_json::to_value(&extracted.charts).unwrap_or_else(|_| json!([]));
    document["raster_fallback_count"] = json!(extracted.total_raster_fallbacks);
    document["raster_fallbacks"] =
        serde_json::to_value(&extracted.raster_fallbacks).unwrap_or_else(|_| json!([]));
    Ok(())
}

pub(crate) fn emit_output(
    mut document: Value,
    options: &RequestOptions,
    extracted: Option<&ExtractedPage>,
    binary: Option<(&BinaryInfo, &[u8])>,
) -> Result<(), String> {
    if let (Some(path), Some((info, raw_bytes))) = (&options.out, binary) {
        std::fs::write(path, raw_bytes)
            .map_err(|err| error("io", &err.to_string(), "Check --out permissions and path"))?;
        println!(
            "{}",
            json!({
                "schema_version": 1,
                "saved_to": path.to_string_lossy(),
                "content_type": info.content_type,
                "bytes": info.bytes,
                "chars": 0,
                "headings": []
            })
        );
        return Ok(());
    }
    let formatted_override = if options.output_controls.is_active() || options.query.is_some() {
        crate::output_controls::apply(
            &mut document,
            &options.output_controls,
            options.format,
            options.query.as_deref(),
        )?
    } else {
        None
    };
    let full = match formatted_override {
        Some(rendered) => rendered,
        None => format_document(&document, options.format)?,
    };
    if let Some(path) = &options.out {
        std::fs::write(path, &full)
            .map_err(|err| error("io", &err.to_string(), "Check --out permissions and path"))?;
        let line_count = full.lines().count();
        let preview = {
            let joined: String = full
                .lines()
                .filter(|line| !line.trim().is_empty())
                .take(6)
                .collect::<Vec<_>>()
                .join("\n");
            let mut chars = joined.chars();
            let snippet: String = chars.by_ref().take(320).collect();
            if chars.next().is_some() {
                format!("{snippet}...")
            } else {
                snippet
            }
        };
        let all_headings: Vec<String> = extracted
            .map(|page| {
                page.headings
                    .iter()
                    .map(|h| rustscrapling_extract::outline::strip_heading_links(h))
                    .collect()
            })
            .unwrap_or_else(|| {
                document
                    .get("headings")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(rustscrapling_extract::outline::strip_heading_links)
                            .collect()
                    })
                    .unwrap_or_default()
            });
        let headings_total = all_headings.len();
        let headings_capped: Vec<String> = all_headings.into_iter().take(15).collect();
        let mut receipt = json!({
            "schema_version": 1,
            "saved_to": path.to_string_lossy(),
            "chars": full.chars().count(),
            "lines": line_count,
            "headings": headings_capped,
            "preview": preview,
        });
        if headings_total > 15 {
            receipt["headings_total"] = json!(headings_total);
        }
        println!("{receipt}");
        return Ok(());
    }
    if let Some(limit) = options.max_chars {
        if full.chars().count() > limit {
            if matches!(options.format, OutputFormat::Json | OutputFormat::Ndjson) {
                // Preserve the JSON envelope and deterministic metadata. Trim the
                // three content representations equally to a Unicode-safe prefix.
                let originals: Vec<String> = ["text", "markdown", "html"]
                    .iter()
                    .map(|field| {
                        document
                            .pointer(&format!("/content/{field}"))
                            .or_else(|| document.get(*field))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    })
                    .collect();
                let fit_content = |doc: &mut Value| -> Result<String, String> {
                    let mut low = 0usize;
                    let mut high = originals
                        .iter()
                        .map(|s| s.chars().count())
                        .max()
                        .unwrap_or(0)
                        .max(
                            doc.get("outline")
                                .map(|v| v.to_string().chars().count())
                                .unwrap_or(0),
                        )
                        .max(
                            doc.get("links")
                                .map(|v| v.to_string().chars().count())
                                .unwrap_or(0),
                        )
                        .max(
                            doc.get("tables")
                                .map(|v| v.to_string().chars().count())
                                .unwrap_or(0),
                        )
                        .max(
                            doc.get("charts")
                                .map(|v| v.to_string().chars().count())
                                .unwrap_or(0),
                        );
                    while low < high {
                        let mid = low + (high - low).div_ceil(2);
                        let mut probe = doc.clone();
                        shrink_contents(&mut probe, &originals, mid);
                        if format_document(&probe, options.format)?.chars().count() <= limit {
                            low = mid;
                        } else {
                            high = mid - 1;
                        }
                    }
                    shrink_contents(doc, &originals, low);
                    format_document(doc, options.format)
                };
                let mut bounded = fit_content(&mut document)?;
                if bounded.chars().count() > limit {
                    // Compact secondary fields so small `--max-chars` values
                    // still return a valid truncated JSON envelope (down to 0-char body).
                    if let Some(obj) = document.as_object_mut() {
                        for key in [
                            "headers",
                            "paragraphs",
                            "headings",
                            "metadata",
                            "extraction",
                            "limitbreak",
                        ] {
                            obj.remove(key);
                        }
                    }
                    bounded = fit_content(&mut document)?;
                }
                let actual = bounded.chars().count();
                if actual > limit {
                    return Err(error(
                        "invalid_request",
                        &format!(
                            "--max-chars {limit} too small for minimal JSON envelope (minimum required: {actual} chars)"
                        ),
                        &format!("Set --max-chars to at least {actual} or use --out"),
                    ));
                }
                print!("{bounded}");
                return Ok(());
            }
            print!("{}", full.chars().take(limit).collect::<String>());
            return Ok(());
        }
    }
    print!("{full}");
    Ok(())
}

fn shrink_contents(document: &mut Value, contents: &[String], limit: usize) {
    document["truncated"] = Value::Bool(true);
    if let Some(content_obj) = document.get_mut("content").and_then(Value::as_object_mut) {
        for (field, content) in ["text", "markdown", "html"].iter().zip(contents) {
            if content_obj.contains_key(*field) {
                content_obj.insert(
                    (*field).to_owned(),
                    Value::String(content.chars().take(limit).collect()),
                );
            }
        }
    } else if let Some(root_obj) = document.as_object_mut() {
        for (field, content) in ["text", "markdown", "html"].iter().zip(contents) {
            if root_obj.get(*field).is_some_and(Value::is_string) {
                root_obj.insert(
                    (*field).to_owned(),
                    Value::String(content.chars().take(limit).collect()),
                );
            }
        }
    }
    // `paragraphs`, `headings`, `outline`, and `links` can be far larger than
    // the content itself, so each gets the same budget: the leading records
    // whose serialized size adds up to at most `limit` chars.
    truncate_json_array(document, "paragraphs", limit);
    truncate_json_array(document, "headings", limit);
    truncate_json_array(document, "outline", limit);
    truncate_json_array(document, "links", limit);
    truncate_json_array(document, "tables", limit);
    truncate_json_array(document, "charts", limit);
    truncate_json_array(document, "raster_fallbacks", limit);
}

fn truncate_json_array(document: &mut Value, key: &str, limit: usize) {
    if let Some(items) = document.get_mut(key).and_then(Value::as_array_mut) {
        let mut used = 0usize;
        let keep = items
            .iter()
            .take_while(|item| {
                used += item.to_string().chars().count() + 1;
                used <= limit
            })
            .count();
        items.truncate(keep);
    }
}

fn fetch_youtube_media_fast_path(
    target: &str,
    options: &RequestOptions,
) -> Result<(Value, DecodedContent, Vec<u8>), String> {
    let client = HttpClient::new(transport_options(options)).map_err(|err| {
        error(
            err.kind.as_str(),
            &err.message,
            "Check network/proxy/TLS settings",
        )
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| error("transport", &e.to_string(), "Check Tokio runtime"))?;
    let langs: Vec<String> = options
        .accept_language
        .as_deref()
        .unwrap_or_default()
        .split([',', ';'])
        .map(|p| p.split('=').next().unwrap_or(p).trim())
        .filter(|s| !s.is_empty() && *s != "*")
        .map(str::to_owned)
        .collect();
    let (doc, page) = runtime
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(options.timeout),
                crate::sources_media::fetch_youtube_document(
                    &client,
                    target,
                    &langs,
                    false,
                    None,
                    options.query.as_deref(),
                ),
            )
            .await
        })
        .map_err(|_| over_budget(options))??;
    let decoded = DecodedContent {
        source: page.markdown.clone(),
        extracted: Some(page),
        binary: None,
        warnings: Vec::new(),
    };
    Ok((doc, decoded, Vec::new()))
}

fn upgrade_media_http_response(
    response: &rustscrapling_http::HttpResponse,
    options: &RequestOptions,
) -> Result<(Value, DecodedContent, Vec<u8>), String> {
    let client = HttpClient::new(transport_options(options)).map_err(|err| {
        error(
            err.kind.as_str(),
            &err.message,
            "Check network/proxy/TLS settings",
        )
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| error("transport", &e.to_string(), "Check Tokio runtime"))?;
    let langs: Vec<String> = options
        .accept_language
        .as_deref()
        .unwrap_or_default()
        .split([',', ';'])
        .map(|p| p.split('=').next().unwrap_or(p).trim())
        .filter(|s| !s.is_empty() && *s != "*")
        .map(str::to_owned)
        .collect();
    let (doc, page) = runtime
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(options.timeout),
                crate::sources_media::extract_media_from_response(
                    &client,
                    response,
                    None,
                    &langs,
                    options.query.as_deref(),
                ),
            )
            .await
        })
        .map_err(|_| over_budget(options))??;
    let decoded = DecodedContent {
        source: page.markdown.clone(),
        extracted: Some(page),
        binary: None,
        warnings: Vec::new(),
    };
    Ok((doc, decoded, response.body.clone()))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wiring_tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        opts: RequestOptions,
    }

    #[test]
    fn compose_browser_init_script_prepends_persona_before_user_script() {
        let persona = Persona::load("chrome_mac_ja").expect("builtin persona");
        let user = InitScript::from_source("window.__userMarker = 42;");

        let only_persona = compose_browser_init_script(Some(&persona), None)
            .expect("persona init script should be produced");
        assert!(only_persona.source().contains("navigator"));
        assert!(only_persona.source().contains("ja-JP"));

        let combined = compose_browser_init_script(Some(&persona), Some(user.clone()))
            .expect("combined init script");
        let persona_pos = combined
            .source()
            .find("Object.defineProperty(navigator, 'language'")
            .expect("persona override present");
        let user_pos = combined
            .source()
            .find("window.__userMarker = 42;")
            .expect("user script present");
        assert!(
            persona_pos < user_pos,
            "persona init script must run before user --init-script"
        );

        let only_user = compose_browser_init_script(None, Some(user))
            .expect("user script preserved without persona");
        assert_eq!(only_user.source(), "window.__userMarker = 42;");
        assert!(compose_browser_init_script(None, None).is_none());
    }

    #[test]
    fn browser_lane_fingerprint_activates_for_vault_resolved_persona() {
        let plain = Wrapper::parse_from(["test"]);
        let persona = Persona::load("chrome_mac_ja").expect("builtin persona");
        let fp = resolve_fingerprint_with_persona(&plain.opts, Some(&persona));

        // Without persona_active (and no CLI flags), no override is emitted.
        assert!(browser_lane_fingerprint_with_persona(&plain.opts, false, &fp).is_none());
        // With persona resolved via --vault-profile, CDP fingerprint override is populated.
        let resolved = browser_lane_fingerprint_with_persona(&plain.opts, true, &fp)
            .expect("vault-resolved persona must populate BrowserLaneOptions::fingerprint");
        assert_eq!(resolved.timezone, fp.timezone);
        assert_eq!(resolved.locale, fp.locale);
    }

    #[test]
    fn daemon_compatible_rejects_custom_distill_dir_flag_and_env() {
        let plain = Wrapper::parse_from(["test"]);
        let prev = std::env::var_os(rustscrapling_fetch::DISTILL_DIR_ENV);
        // SAFETY: serialized within this test; restored immediately after check.
        std::env::set_var(rustscrapling_fetch::DISTILL_DIR_ENV, "/tmp/custom-distill");
        let compat_with_env = daemon_compatible(&plain.opts);
        match prev {
            Some(v) => std::env::set_var(rustscrapling_fetch::DISTILL_DIR_ENV, v),
            None => std::env::remove_var(rustscrapling_fetch::DISTILL_DIR_ENV),
        }
        assert!(
            !compat_with_env,
            "RUSTSCRAPLING_DISTILL_DIR must bypass daemon routing"
        );

        let flagged = Wrapper::parse_from(["test", "--distill-dir", "/tmp/custom-distill"]);
        assert!(!daemon_compatible(&flagged.opts));
    }
}
