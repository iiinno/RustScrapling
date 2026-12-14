//! CLI subcommand `rscr app` for the opt-in Mobile App Client Layer (Issue #313).
//!
//! Subcommands:
//! - `rscr app learn --har <capture.har> --name <id> [--platform ios|android] [--vault-profile <p>] [--vault <path>] [--store <dir>]`
//! - `rscr app fetch <name-or-url> [--store <dir>] [--vault <path>] [--md | --json] [--fallback-url <url>]`
//! - `rscr app list [--store <dir>]`
//! - `rscr app check [<name>] [--store <dir>] [--vault <path>] [--live]`
//! - `rscr app remove <name> [--store <dir>]`

use std::fmt::Write as _;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use rustscrapling_fetch::app_client::now_unix_secs;
use rustscrapling_fetch::{
    execute_app_fetch, learn_from_har_str, record_app_outcome_in_learning,
    redact_secrets_from_json, redact_secrets_from_str, AppAdapterStore, AppCaptureError,
    AppClientAdapter, AppFallbackReason, AppFallbackSignal, AppFetchOutcome, AppPlatform,
    LearnOptions, LearningStore, LocalVault, VaultConfig,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use serde_json::{json, Value};

use crate::vault::{resolve_vault_path, VAULT_PASSPHRASE_ENV};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CliAppPlatform {
    Ios,
    Android,
}

impl From<CliAppPlatform> for AppPlatform {
    fn from(p: CliAppPlatform) -> Self {
        match p {
            CliAppPlatform::Ios => AppPlatform::Ios,
            CliAppPlatform::Android => AppPlatform::Android,
        }
    }
}

#[derive(Args)]
pub struct AppArgs {
    #[command(subcommand)]
    pub action: AppAction,
}

#[derive(Subcommand)]
pub enum AppAction {
    /// Learn a mobile app client adapter from a proxy-captured HAR 1.2 JSON file.
    Learn {
        /// Path to a HAR 1.2 JSON capture recorded from a mobile app proxy.
        #[arg(long)]
        har: PathBuf,
        /// Unique adapter name (saved as `<store>/<name>.toml`).
        #[arg(long)]
        name: String,
        /// Override detected mobile platform (`ios` or `android`).
        #[arg(long, value_enum)]
        platform: Option<CliAppPlatform>,
        /// Bind stripped credential headers to a Read-Only Auth Vault profile name.
        #[arg(long)]
        vault_profile: Option<String>,
        /// Encrypted local vault file path for sealing extracted credentials.
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Directory for storing learned app client adapters.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Optional Web/HTTP fallback URL when the app API degrades or drifts.
        #[arg(long)]
        fallback_url: Option<String>,
        /// Read the vault passphrase from this file instead of RUSTSCRAPLING_VAULT_PASSPHRASE.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
    },
    /// Fetch content using a learned mobile app client adapter.
    Fetch {
        /// Learned adapter name or target URL matching a stored adapter host.
        target: String,
        /// Directory where learned app client adapters are stored.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Encrypted local vault file path used to resolve vault secret references.
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Print extracted content as clean Markdown.
        #[arg(long, conflicts_with = "json")]
        md: bool,
        /// Print structured JSON output (default).
        #[arg(long, conflicts_with = "md")]
        json: bool,
        /// Web/HTTP fallback URL to fetch automatically when the app tier returns 401/403/410/426 or schema drift.
        #[arg(long)]
        fallback_url: Option<String>,
        /// Optional explicit API endpoint URL override (uses adapter headers and mapping).
        #[arg(long)]
        url: Option<String>,
        /// Read the vault passphrase from this file instead of RUSTSCRAPLING_VAULT_PASSPHRASE.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
        /// Request timeout in seconds.
        #[arg(long, default_value_t = 20)]
        timeout: u64,
        /// Bypass environment HTTP/HTTPS proxies.
        #[arg(long)]
        direct: bool,
        /// Optional SQLite learning database path to record per-domain app-tier freshness and outcomes.
        #[arg(long)]
        learning_db: Option<PathBuf>,
    },
    /// List all learned mobile app client adapters and their health status.
    List {
        /// Directory where learned app client adapters are stored.
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Audit adapter secret isolation, freshness, and optional live endpoint health.
    Check {
        /// Optional adapter name to check (checks all stored adapters when omitted).
        name: Option<String>,
        /// Directory where learned app client adapters are stored.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Encrypted local vault file path used when `--live` is enabled.
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Probe the live app endpoint and update stored health status.
        #[arg(long)]
        live: bool,
        /// Read the vault passphrase from this file instead of RUSTSCRAPLING_VAULT_PASSPHRASE.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
        /// Request timeout in seconds (when `--live` is enabled).
        #[arg(long, default_value_t = 15)]
        timeout: u64,
        /// Bypass environment HTTP/HTTPS proxies (when `--live` is enabled).
        #[arg(long)]
        direct: bool,
    },
    /// Remove a stored mobile app client adapter.
    #[command(alias = "rm")]
    Remove {
        /// Name of the adapter to remove.
        name: String,
        /// Directory where learned app client adapters are stored.
        #[arg(long)]
        store: Option<PathBuf>,
    },
}

fn store_from_arg(store: Option<&Path>) -> AppAdapterStore {
    match store {
        Some(dir) => AppAdapterStore::new(dir),
        None => AppAdapterStore::new(AppAdapterStore::default_dir()),
    }
}

fn read_passphrase_opt(passphrase_file: Option<&Path>) -> Result<Option<String>, String> {
    if let Some(path) = passphrase_file {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("reading passphrase file {}: {e}", path.display()))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']).to_owned();
        return Ok(Some(trimmed));
    }
    match std::env::var(VAULT_PASSPHRASE_ENV) {
        Ok(val) if !val.is_empty() => Ok(Some(val)),
        _ => Ok(None),
    }
}

fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut last = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0x00..=0x1f => {
                out.push_str(&s[last..i]);
                let _ = write!(out, "\\u{b:04x}");
                last = i + 1;
                continue;
            }
            _ => continue,
        };
        out.push_str(&s[last..i]);
        out.push_str(esc);
        last = i + 1;
    }
    out.push_str(&s[last..]);
    out.push('"');
}

fn write_pretty_json_to<W: std::io::Write>(writer: &mut W, value: &Value) {
    let _ = serde_json::to_writer_pretty(&mut *writer, value);
    let _ = writer.write_all(b"\n");
}

fn print_pretty_json(value: &Value) {
    let stdout = std::io::stdout();
    let mut out = BufWriter::with_capacity(16 * 1024, stdout.lock());
    write_pretty_json_to(&mut out, value);
    let _ = out.flush();
}

fn structured_error_json(kind: &str, message: &str, hint: &str, extra: Value) -> String {
    let is_empty_extra = match &extra {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        _ => false,
    };
    if is_empty_extra {
        let mut out = String::with_capacity(72 + kind.len() + message.len() + hint.len());
        out.push_str("{\"schema_version\":1,\"error\":{\"kind\":");
        push_json_escaped(&mut out, kind);
        out.push_str(",\"message\":");
        push_json_escaped(&mut out, message);
        out.push_str(",\"hint\":");
        push_json_escaped(&mut out, hint);
        out.push_str("}}");
        return out;
    }
    let mut err_obj = serde_json::Map::new();
    err_obj.insert("kind".into(), Value::String(kind.to_owned()));
    err_obj.insert("message".into(), Value::String(message.to_owned()));
    err_obj.insert("hint".into(), Value::String(hint.to_owned()));
    if let Value::Object(map) = extra {
        for (k, v) in map {
            err_obj.insert(k, v);
        }
    }
    json!({
        "schema_version": 1,
        "error": Value::Object(err_obj),
    })
    .to_string()
}

fn capture_error_to_cli(err: AppCaptureError) -> String {
    match err {
        AppCaptureError::CertPinned { host, reason, hint } => structured_error_json(
            "cert_pinned",
            &format!("TLS certificate pinning prevented mobile app capture for '{host}': {reason}"),
            &hint,
            json!({
                "host": host,
                "reason": reason,
                "fallback_tiers": ["web", "http", "browser"],
            }),
        ),
        AppCaptureError::InvalidHar { reason } => structured_error_json(
            "invalid_arguments",
            &format!("Invalid HAR 1.2 capture: {reason}"),
            "Export a valid HAR 1.2 JSON file from your mobile proxy capture and retry",
            json!({}),
        ),
        AppCaptureError::NoApiEndpointFound { reason } => structured_error_json(
            "empty_content",
            &format!("No JSON API endpoint found in HAR capture: {reason}"),
            "Ensure the capture includes at least one 2xx JSON API response from the app",
            json!({}),
        ),
        AppCaptureError::Io { reason } => structured_error_json(
            "io_error",
            &reason,
            "Check file permissions and paths",
            json!({}),
        ),
    }
}

struct ResolvedAppSecrets {
    headers: Vec<(String, String)>,
    query_params: Vec<(String, String)>,
    raw_secrets: Vec<String>,
    resolved_count: usize,
}

fn resolve_adapter_secrets(
    adapter: &AppClientAdapter,
    target_url: &str,
    vault_arg: Option<&Path>,
    passphrase_file: Option<&Path>,
) -> Result<ResolvedAppSecrets, String> {
    let mut out = ResolvedAppSecrets {
        headers: Vec::with_capacity(adapter.vault_refs.len()),
        query_params: Vec::new(),
        raw_secrets: Vec::with_capacity(adapter.vault_refs.len()),
        resolved_count: 0,
    };
    if adapter.vault_refs.is_empty() {
        return Ok(out);
    }

    // 1. If a Read-Only Auth Vault profile is bound, try resolving it first.
    let mut resolved_profiles = std::collections::HashSet::new();
    for vref in &adapter.vault_refs {
        if let Some(ref profile) = vref.vault_profile {
            if resolved_profiles.insert(profile.as_str()) {
                if let Ok(resolved) = crate::vault::resolve_profile_for_request(
                    profile,
                    vault_arg,
                    &adapter.endpoint.method,
                    target_url,
                    false,
                ) {
                    for (k, v) in resolved.headers {
                        out.raw_secrets.push(v.clone());
                        out.headers.push((k, v));
                        out.resolved_count += 1;
                    }
                }
            }
        }
    }

    // 2. Also resolve direct `app:<name>` entries stored in LocalVault when available.
    let vault_path = resolve_vault_path(vault_arg);
    if !vault_path.exists() {
        return Ok(out);
    }
    let Some(passphrase) = read_passphrase_opt(passphrase_file)? else {
        return Ok(out);
    };
    let vault = LocalVault::new(VaultConfig::new(&vault_path));
    for vref in &adapter.vault_refs {
        let already_present = vref.location == "header"
            && out
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(&vref.header_name));
        if already_present {
            continue;
        }
        if let Ok(Some(val)) = vault.get_secret(
            passphrase.as_bytes(),
            &vref.vault_scope,
            &vref.vault_key,
            Some(&adapter.endpoint.host),
        ) {
            if !val.is_empty() {
                out.raw_secrets.push(val.clone());
                if vref.location == "query" {
                    out.query_params.push((vref.header_name.clone(), val));
                } else {
                    out.headers.push((vref.header_name.clone(), val));
                }
                out.resolved_count += 1;
            }
        }
    }

    Ok(out)
}

fn build_http_client(timeout_secs: u64, direct: bool) -> Result<HttpClient, String> {
    HttpClient::new(HttpOptions {
        timeout: Duration::from_secs(timeout_secs.max(1)),
        direct,
        ..HttpOptions::default()
    })
    .map_err(|e| format!("initializing HTTP client: {e}"))
}

fn fallback_error_kind(reason: AppFallbackReason) -> &'static str {
    match reason {
        AppFallbackReason::AuthRejected => "auth_required",
        AppFallbackReason::EndpointGone => "app_endpoint_gone",
        AppFallbackReason::UpgradeRequired => "app_upgrade_required",
        AppFallbackReason::SchemaDrift => "app_schema_drift",
        AppFallbackReason::CertPinned => "cert_pinned",
        AppFallbackReason::AdapterBroken => "app_adapter_broken",
        AppFallbackReason::HttpError => "http_error",
    }
}

async fn execute_web_fallback(
    client: &HttpClient,
    fallback_url: &str,
    signal: &AppFallbackSignal,
    adapter: &AppClientAdapter,
    secrets_to_redact: &[String],
    as_markdown: bool,
) -> Result<(), String> {
    let resp = client
        .request(HttpRequest::get(fallback_url))
        .await
        .map_err(|e| {
            structured_error_json(
                "http_error",
                &format!("Web fallback fetch to '{fallback_url}' failed: {e}"),
                "Retry with `rscr auto <url>` or check network connectivity",
                json!({
                    "fallback_signal": signal,
                    "adapter_health": adapter.health,
                }),
            )
        })?;

    let raw_body = String::from_utf8_lossy(&resp.body).into_owned();
    let content_type = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.to_ascii_lowercase())
        .unwrap_or_default();

    let markdown = if content_type.contains("html") || raw_body.trim_start().starts_with('<') {
        rustscrapling_extract::markdown(&raw_body).unwrap_or_else(|_| raw_body.clone())
    } else {
        raw_body
    };
    let clean_md = redact_secrets_from_str(&markdown, secrets_to_redact);

    if as_markdown {
        println!("{clean_md}");
        return Ok(());
    }

    let mut payload = json!({
        "schema_version": 1,
        "adapter": adapter.name,
        "tier": "web_fallback",
        "fallback_triggered": true,
        "fallback_signal": signal,
        "adapter_health": adapter.health,
        "url": resp.final_url,
        "status": resp.status,
        "markdown": clean_md,
    });
    redact_secrets_from_json(&mut payload, secrets_to_redact);
    print_pretty_json(&payload);
    Ok(())
}

pub fn run_app(args: AppArgs) -> Result<(), String> {
    match args.action {
        AppAction::Learn {
            har,
            name,
            platform,
            vault_profile,
            vault,
            store,
            fallback_url,
            passphrase_file,
        } => {
            let har_raw = std::fs::read_to_string(&har).map_err(|e| {
                structured_error_json(
                    "io_error",
                    &format!("reading HAR file {}: {e}", har.display()),
                    "Verify the --har file path exists and is readable",
                    json!({}),
                )
            })?;

            let learned = learn_from_har_str(
                &har_raw,
                LearnOptions {
                    name,
                    platform_override: platform.map(AppPlatform::from),
                    vault_profile,
                    fallback_url,
                },
            )
            .map_err(capture_error_to_cli)?;

            // Seal extracted secrets into LocalVault if vault + passphrase are provided.
            let mut secrets_sealed_in_vault = 0usize;
            if !learned.extracted_secrets.is_empty() {
                if let Some(passphrase) = read_passphrase_opt(passphrase_file.as_deref())? {
                    let has_vault_target =
                        vault.is_some() || std::env::var(crate::vault::VAULT_PATH_ENV).is_ok();
                    if has_vault_target {
                        let vault_path = resolve_vault_path(vault.as_deref());
                        let local_vault = LocalVault::new(VaultConfig::new(&vault_path));
                        for sec in &learned.extracted_secrets {
                            local_vault
                                .set_secret(
                                    passphrase.as_bytes(),
                                    &sec.vault_ref.vault_scope,
                                    &sec.vault_ref.vault_key,
                                    &sec.raw_value,
                                )
                                .map_err(|e| {
                                    structured_error_json(
                                        "vault_error",
                                        &format!("failed sealing app secret into vault: {e}"),
                                        "Check vault passphrase and file permissions",
                                        json!({}),
                                    )
                                })?;
                            secrets_sealed_in_vault += 1;
                        }
                    }
                }
            }

            let store = store_from_arg(store.as_deref());
            let saved_path = store.save_adapter(&learned.adapter)?;

            let receipt = json!({
                "schema_version": 1,
                "action": "app_learn",
                "name": learned.adapter.name,
                "stored_path": saved_path.to_string_lossy(),
                "identity": learned.adapter.identity,
                "endpoint": learned.adapter.endpoint,
                "mapping": learned.adapter.mapping,
                "vault_refs": learned.adapter.vault_refs,
                "stripped_secret_headers": learned.stripped_secret_headers,
                "secrets_sealed_in_vault": secrets_sealed_in_vault,
                "health": learned.adapter.health,
            });
            print_pretty_json(&receipt);
            Ok(())
        }
        AppAction::Fetch {
            target,
            store,
            vault,
            md,
            json: _,
            fallback_url,
            url,
            passphrase_file,
            timeout,
            direct,
            learning_db,
        } => {
            let store = store_from_arg(store.as_deref());
            let (mut adapter, target_url_override) = if target.starts_with("http://")
                || target.starts_with("https://")
            {
                let found = store.find_by_url(&target)?.ok_or_else(|| {
                        structured_error_json(
                            "not_found",
                            &format!("no learned app adapter matches URL '{target}'"),
                            "Run `rscr app learn --har <capture.har> --name <id>` first or pass an adapter name",
                            json!({}),
                        )
                    })?;
                (found, Some(url.unwrap_or(target)))
            } else {
                let found = store.load(&target).map_err(|e| {
                    structured_error_json(
                        "not_found",
                        &e,
                        "Run `rscr app list` to inspect stored adapters",
                        json!({}),
                    )
                })?;
                (found, url)
            };

            let effective_url = target_url_override
                .as_deref()
                .unwrap_or(&adapter.endpoint.url_template)
                .to_owned();
            let resolved_secrets = resolve_adapter_secrets(
                &adapter,
                &effective_url,
                vault.as_deref(),
                passphrase_file.as_deref(),
            )?;

            let client = build_http_client(timeout, direct)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("building tokio runtime: {e}"))?;

            let started = std::time::Instant::now();
            let outcome = runtime.block_on(execute_app_fetch(
                &client,
                &mut adapter,
                target_url_override.as_deref(),
                &resolved_secrets.headers,
                &resolved_secrets.query_params,
                fallback_url.as_deref(),
            ))?;
            let elapsed_ms = started.elapsed().as_millis() as u64;

            // Always persist updated freshness/health state back to the adapter store.
            let _ = store.save_adapter(&adapter);
            if let Some(ref db_path) = learning_db {
                if let Ok(learning) = LearningStore::open(db_path) {
                    let succeeded = matches!(outcome, AppFetchOutcome::Success { .. });
                    let _ =
                        record_app_outcome_in_learning(&learning, &adapter, succeeded, elapsed_ms);
                }
            }

            match outcome {
                AppFetchOutcome::Success {
                    status,
                    final_url,
                    extracted,
                    ..
                } => {
                    if md {
                        let clean_md = redact_secrets_from_str(
                            &extracted.markdown,
                            &resolved_secrets.raw_secrets,
                        );
                        println!("{clean_md}");
                        return Ok(());
                    }
                    let mut payload = json!({
                        "schema_version": 1,
                        "adapter": adapter.name,
                        "tier": "app_client",
                        "platform": adapter.identity.platform,
                        "app_id": adapter.identity.app_id,
                        "app_version": adapter.identity.app_version,
                        "url": final_url,
                        "status": status,
                        "items": extracted.items,
                        "markdown": extracted.markdown,
                        "vault_secrets_applied": resolved_secrets.resolved_count,
                        "adapter_health": adapter.health,
                    });
                    redact_secrets_from_json(&mut payload, &resolved_secrets.raw_secrets);
                    print_pretty_json(&payload);
                    Ok(())
                }
                AppFetchOutcome::FallbackRequired {
                    signal,
                    body_excerpt,
                } => {
                    if let Some(fb_url) = signal.fallback_url.as_deref() {
                        return runtime.block_on(execute_web_fallback(
                            &client,
                            fb_url,
                            &signal,
                            &adapter,
                            &resolved_secrets.raw_secrets,
                            md,
                        ));
                    }
                    let kind = fallback_error_kind(signal.reason);
                    let clean_excerpt = body_excerpt
                        .map(|ex| redact_secrets_from_str(&ex, &resolved_secrets.raw_secrets));
                    Err(structured_error_json(
                        kind,
                        &signal.detail,
                        "Pass `--fallback-url <URL>` or fall back to `rscr auto <URL>`",
                        json!({
                            "adapter": adapter.name,
                            "fallback_signal": signal,
                            "adapter_health": adapter.health,
                            "body_excerpt": clean_excerpt,
                        }),
                    ))
                }
                AppFetchOutcome::CertPinned(err) => Err(capture_error_to_cli(err)),
            }
        }
        AppAction::List { store } => {
            let store = store_from_arg(store.as_deref());
            let adapters = store.list()?;
            let rows: Vec<Value> = adapters
                .iter()
                .map(|a| {
                    json!({
                        "name": a.name,
                        "app_id": a.identity.app_id,
                        "app_version": a.identity.app_version,
                        "platform": a.identity.platform,
                        "host": a.endpoint.host,
                        "status": a.health.status,
                        "last_success_at": a.health.last_success_at,
                        "consecutive_failures": a.health.consecutive_failures,
                        "vault_ref_count": a.vault_refs.len(),
                    })
                })
                .collect();
            let payload = json!({
                "schema_version": 1,
                "store_dir": store.dir().to_string_lossy(),
                "count": rows.len(),
                "adapters": rows,
            });
            print_pretty_json(&payload);
            Ok(())
        }
        AppAction::Check {
            name,
            store,
            vault,
            live,
            passphrase_file,
            timeout,
            direct,
        } => {
            let store = store_from_arg(store.as_deref());
            let mut adapters = match name {
                Some(n) => vec![store.load(&n).map_err(|e| {
                    structured_error_json(
                        "not_found",
                        &e,
                        "Run `rscr app list` to see available adapters",
                        json!({}),
                    )
                })?],
                None => store.list()?,
            };

            let now = now_unix_secs();
            let mut results = Vec::new();
            let mut all_healthy = true;

            let runtime = if live {
                Some(
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| format!("building tokio runtime: {e}"))?,
                )
            } else {
                None
            };
            let client = if live {
                Some(build_http_client(timeout, direct)?)
            } else {
                None
            };

            for adapter in &mut adapters {
                let secret_violations = adapter.audit_secret_isolation();
                let mut fallback_signal: Option<AppFallbackSignal> = None;
                let mut cert_pinned: Option<AppCaptureError> = None;

                if let (Some(rt), Some(http)) = (&runtime, &client) {
                    let resolved_secrets = resolve_adapter_secrets(
                        adapter,
                        &adapter.endpoint.url_template,
                        vault.as_deref(),
                        passphrase_file.as_deref(),
                    )?;
                    let outcome = rt.block_on(execute_app_fetch(
                        http,
                        adapter,
                        None,
                        &resolved_secrets.headers,
                        &resolved_secrets.query_params,
                        None,
                    ))?;
                    let _ = store.save_adapter(adapter);
                    match outcome {
                        AppFetchOutcome::Success { .. } => {}
                        AppFetchOutcome::FallbackRequired { signal, .. } => {
                            fallback_signal = Some(signal);
                        }
                        AppFetchOutcome::CertPinned(err) => {
                            cert_pinned = Some(err);
                        }
                    }
                }

                let ok = secret_violations.is_empty()
                    && fallback_signal.is_none()
                    && cert_pinned.is_none()
                    && adapter.health.status != rustscrapling_fetch::AppHealthStatus::Broken;
                if !ok {
                    all_healthy = false;
                }

                results.push(json!({
                    "name": adapter.name,
                    "host": adapter.endpoint.host,
                    "platform": adapter.identity.platform,
                    "status": adapter.health.status,
                    "last_success_at": adapter.health.last_success_at,
                    "consecutive_failures": adapter.health.consecutive_failures,
                    "stale_7d": adapter.is_stale(now, 7 * 86_400),
                    "secret_isolation_ok": secret_violations.is_empty(),
                    "secret_violations": secret_violations,
                    "fallback_signal": fallback_signal,
                    "cert_pinned": cert_pinned,
                }));
            }

            let payload = json!({
                "schema_version": 1,
                "live": live,
                "all_healthy": all_healthy,
                "checked": results.len(),
                "results": results,
            });
            print_pretty_json(&payload);
            Ok(())
        }
        AppAction::Remove { name, store } => {
            let store = store_from_arg(store.as_deref());
            let removed = store.remove_adapter(&name)?;
            if !removed {
                return Err(structured_error_json(
                    "not_found",
                    &format!(
                        "app adapter '{name}' not found in {}",
                        store.dir().display()
                    ),
                    "Run `rscr app list` to see available adapters",
                    json!({}),
                ));
            }
            let payload = json!({
                "schema_version": 1,
                "action": "app_remove",
                "name": name,
                "removed": true,
            });
            print_pretty_json(&payload);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_error_json_fast_path_produces_valid_json() {
        let raw = structured_error_json("not_found", "missing \"a\"\nline", "hint", json!({}));
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["error"]["kind"], "not_found");
        assert_eq!(parsed["error"]["message"], "missing \"a\"\nline");
        assert_eq!(parsed["error"]["hint"], "hint");
    }

    #[test]
    #[ignore]
    fn bench_l3_08_app_client() {
        use std::hint::black_box;
        use std::time::Instant;

        let iters = 20_000;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(structured_error_json(
                "not_found",
                "app adapter 'demo' not found in /tmp/store",
                "Run `rscr app list` to see available adapters",
                json!({}),
            ));
        }
        let d_err = t0.elapsed();

        let payload = json!({
            "schema_version": 1,
            "adapter": "demo_app",
            "tier": "app_client",
            "items": (0..50).map(|i| json!({"id": i, "title": format!("Item {i}"), "body": "sample text ".repeat(20)})).collect::<Vec<_>>(),
            "markdown": "## Heading\n\n".repeat(400),
        });
        let iters_ser = 500;
        let t0 = Instant::now();
        let mut sink = Vec::with_capacity(65_536);
        for _ in 0..iters_ser {
            sink.clear();
            write_pretty_json_to(&mut sink, &payload);
            black_box(sink.len());
        }
        let d_ser = t0.elapsed();

        eprintln!(
            "BENCH app_client | structured_error_json={:.2}us | pretty_json_payload={:.2}us",
            d_err.as_secs_f64() * 1e6 / iters as f64,
            d_ser.as_secs_f64() * 1e6 / iters_ser as f64,
        );
    }
}
