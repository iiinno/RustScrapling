//! `rscr adapter` — HAR-to-API compiler CLI (`learn`, `list`, `show`, `check`,
//! `run`, `remove`) with Read-Only Auth Vault secret isolation and schema-drift
//! fallback (#309).

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use rustscrapling_extract::{extract as extract_html, ExtractOptions};
use rustscrapling_fetch::{
    compile_har, execute_adapter, AdapterBroken, AdapterRunOptions, AdapterStore,
    HarCompileOptions, SiteAdapter,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AdapterFileFormat {
    Toml,
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AdapterRunFormat {
    Json,
    Md,
}

#[derive(Args)]
pub struct AdapterArgs {
    #[command(subcommand)]
    pub action: AdapterAction,
}

#[derive(Subcommand)]
pub enum AdapterAction {
    /// Compile a HAR 1.2 browser recording into a reusable declarative SiteAdapter.
    ///
    /// Credentials (Cookie, Authorization, X-Api-Key, CSRF/session tokens, and
    /// sensitive query params) are separated from the adapter definition and
    /// optionally stored in the encrypted Auth Vault via `--vault-profile`.
    /// The raw HAR file is never copied or retained.
    Learn {
        /// Path to the input HAR 1.2 JSON file.
        #[arg(long)]
        har: PathBuf,
        /// Custom adapter identifier (defaults to sanitized host name).
        #[arg(long)]
        name: Option<String>,
        /// Optional Read-Only Auth Vault profile name to store extracted secrets under.
        #[arg(long)]
        vault_profile: Option<String>,
        /// Encrypted Auth Vault file path (defaults to RUSTSCRAPLING_VAULT_PATH).
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Read vault passphrase from this file instead of RUSTSCRAPLING_VAULT_PASSPHRASE.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
        /// Directory where compiled adapter files are stored.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Serialization format for the saved adapter file.
        #[arg(long, value_enum, default_value_t = AdapterFileFormat::Toml)]
        file_format: AdapterFileFormat,
    },
    /// List learned site adapters in the adapter store.
    List {
        /// Directory where compiled adapter files are stored.
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Inspect a saved site adapter definition (JSON envelope or raw TOML/JSON).
    Show {
        /// Adapter identifier or path to an adapter file.
        id: String,
        /// Directory where compiled adapter files are stored.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Print the raw human-editable TOML/JSON file verbatim.
        #[arg(long)]
        raw: bool,
    },
    /// Health-check an adapter against its live API endpoint and validate its schema fingerprint.
    Check {
        /// Adapter identifier or path to an adapter file.
        id: String,
        /// Optional endpoint URL override.
        #[arg(long)]
        url: Option<String>,
        /// Optional Read-Only Auth Vault profile override.
        #[arg(long)]
        vault_profile: Option<String>,
        /// Encrypted Auth Vault file path.
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Directory where compiled adapter files are stored.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Bypass environment proxies (useful for loopback/local tests).
        #[arg(long)]
        direct: bool,
        /// Request timeout in seconds.
        #[arg(long, default_value_t = 15)]
        timeout: u64,
    },
    /// Execute a learned adapter (with pagination and schema-drift detection/fallback).
    Run {
        /// Adapter identifier, adapter file path, or target http(s):// URL.
        target: String,
        /// Explicit adapter identifier when `target` is a URL.
        #[arg(long)]
        adapter: Option<String>,
        /// Maximum number of pages to fetch across pagination.
        #[arg(long, default_value_t = 1)]
        max_pages: usize,
        /// Output format (`json` or `md`).
        #[arg(long, value_enum, default_value_t = AdapterRunFormat::Json)]
        format: AdapterRunFormat,
        /// Save full output to a file and print a compact JSON receipt to stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Optional Read-Only Auth Vault profile override.
        #[arg(long)]
        vault_profile: Option<String>,
        /// Encrypted Auth Vault file path.
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Directory where compiled adapter files are stored.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Fall back to HTTP page fetch/extraction when schema drift, 401/403, or 5xx occurs.
        #[arg(long)]
        fallback: bool,
        /// Explicit fallback page URL to fetch when the adapter breaks (implies `--fallback`).
        #[arg(long)]
        fallback_url: Option<String>,
        /// Bypass environment proxies (useful for loopback/local tests).
        #[arg(long)]
        direct: bool,
        /// Request timeout in seconds.
        #[arg(long, default_value_t = 20)]
        timeout: u64,
    },
    /// Remove a learned adapter from the adapter store.
    #[command(alias = "rm")]
    Remove {
        /// Adapter identifier to remove.
        id: String,
        /// Directory where compiled adapter files are stored.
        #[arg(long)]
        store: Option<PathBuf>,
    },
}

fn typed_error(kind: &str, message: &str, hint: &str) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message,
            "hint": hint,
        }
    })
    .to_string()
}

fn adapter_broken_error(broken: &AdapterBroken) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": "adapter_broken",
            "message": broken.to_string(),
            "hint": "Re-learn the adapter with `rscr adapter learn --har <session.har>` or re-run with `--fallback` / `--fallback-url <URL>`",
            "adapter_broken": broken,
        }
    })
    .to_string()
}

fn open_store(store: Option<&Path>) -> AdapterStore {
    match store {
        Some(dir) => AdapterStore::new(dir),
        None => AdapterStore::new(AdapterStore::default_dir()),
    }
}

fn build_http_client(direct: bool, timeout_secs: u64) -> Result<HttpClient, String> {
    let opts = HttpOptions {
        direct,
        timeout: Duration::from_secs(timeout_secs.max(1)),
        retries: 0,
        ..HttpOptions::default()
    };
    HttpClient::new(opts)
        .map_err(|e| typed_error(e.kind.as_str(), &e.message, "Check HTTP client options"))
}

fn resolve_vault_auth_if_needed(
    adapter: &SiteAdapter,
    cli_profile: Option<&str>,
    vault_path: Option<&Path>,
    target_url: &str,
) -> Result<Option<crate::vault::ResolvedVaultAuth>, String> {
    let Some(profile) = cli_profile.or(adapter.auth.vault_profile.as_deref()) else {
        return Ok(None);
    };
    let resolved = crate::vault::resolve_profile_for_request(
        profile,
        vault_path,
        &adapter.method,
        target_url,
        false,
    )?;
    Ok(Some(resolved))
}

pub fn run(args: AdapterArgs, _no_input: bool) -> Result<(), String> {
    match args.action {
        AdapterAction::Learn {
            har,
            name,
            vault_profile,
            vault,
            passphrase_file,
            store,
            file_format,
        } => run_learn(
            &har,
            name,
            vault_profile,
            vault.as_deref(),
            passphrase_file.as_deref(),
            store.as_deref(),
            file_format,
        ),
        AdapterAction::List { store } => run_list(store.as_deref()),
        AdapterAction::Show { id, store, raw } => run_show(&id, store.as_deref(), raw),
        AdapterAction::Check {
            id,
            url,
            vault_profile,
            vault,
            store,
            direct,
            timeout,
        } => run_check(
            &id,
            url.as_deref(),
            vault_profile.as_deref(),
            vault.as_deref(),
            store.as_deref(),
            direct,
            timeout,
        ),
        AdapterAction::Run {
            target,
            adapter,
            max_pages,
            format,
            out,
            vault_profile,
            vault,
            store,
            fallback,
            fallback_url,
            direct,
            timeout,
        } => run_execute(
            &target,
            adapter.as_deref(),
            max_pages,
            format,
            out.as_deref(),
            vault_profile.as_deref(),
            vault.as_deref(),
            store.as_deref(),
            fallback || fallback_url.is_some(),
            fallback_url.as_deref(),
            direct,
            timeout,
        ),
        AdapterAction::Remove { id, store } => run_remove(&id, store.as_deref()),
    }
}

fn run_learn(
    har_path: &Path,
    name: Option<String>,
    vault_profile: Option<String>,
    vault_path: Option<&Path>,
    passphrase_file: Option<&Path>,
    store_dir: Option<&Path>,
    file_format: AdapterFileFormat,
) -> Result<(), String> {
    let raw_har = std::fs::read_to_string(har_path).map_err(|e| {
        typed_error(
            "invalid_arguments",
            &format!("reading HAR file {}: {e}", har_path.display()),
            "Pass a valid readable HAR 1.2 JSON file via --har",
        )
    })?;

    let compiled = compile_har(
        &raw_har,
        &HarCompileOptions {
            name,
            vault_profile: vault_profile.clone(),
        },
    )
    .map_err(|e| {
        typed_error(
            "invalid_request",
            &e,
            "Ensure the HAR file contains at least one 2xx JSON API response",
        )
    })?;

    // If `--vault-profile` is requested and secrets were extracted, store them in
    // the encrypted Auth Vault immediately without logging or echoing any value.
    let mut vault_stored_path: Option<PathBuf> = None;
    if let Some(ref profile) = vault_profile {
        if compiled.extracted_secrets.has_secrets() {
            let cookie = compiled
                .extracted_secrets
                .cookie
                .as_ref()
                .map(|z| z.as_str().to_owned());
            let bearer = compiled
                .extracted_secrets
                .bearer
                .as_ref()
                .map(|z| z.as_str().to_owned());
            let headers: Vec<(String, String)> = compiled
                .extracted_secrets
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().to_owned()))
                .collect();
            let stored = crate::vault::store_bundle_profile(
                profile,
                &compiled.adapter.domain,
                cookie,
                bearer,
                headers,
                vault_path,
                passphrase_file,
            )
            .map_err(|e| {
                typed_error(
                    "auth_required",
                    &format!("storing extracted HAR secrets in Auth Vault: {e}"),
                    "Set RUSTSCRAPLING_VAULT_PASSPHRASE or pass --passphrase-file",
                )
            })?;
            vault_stored_path = Some(stored);
        }
    }

    let store = open_store(store_dir);
    let as_json = file_format == AdapterFileFormat::Json;
    let saved_path = store
        .save_adapter(&compiled.adapter, as_json)
        .map_err(|e| {
            typed_error(
                "io",
                &e,
                "Check write permissions on the adapter store directory",
            )
        })?;

    // Defense-in-depth: confirm the written file contains zero plaintext secrets.
    let written = std::fs::read_to_string(&saved_path).unwrap_or_default();
    for secret in compiled.extracted_secrets.plaintext_values() {
        if !secret.is_empty() && written.contains(secret) {
            let _ = std::fs::remove_file(&saved_path);
            return Err(typed_error(
                "internal",
                "aborted save: secret leak guard triggered on adapter file",
                "Report this bug; no adapter file was kept",
            ));
        }
    }

    let receipt = json!({
        "schema_version": 1,
        "status": "learned",
        "adapter_id": compiled.adapter.id,
        "domain": compiled.adapter.domain,
        "endpoint_template": compiled.adapter.endpoint_template,
        "pagination": compiled.adapter.pagination,
        "vault_profile": compiled.adapter.auth.vault_profile,
        "vault_stored": vault_stored_path.is_some(),
        "secret_slots": compiled.adapter.auth.secret_slots,
        "saved_to": saved_path.to_string_lossy(),
        "har_retained": false,
        "stats": compiled.stats,
    });
    println!("{receipt}");
    Ok(())
}

fn run_list(store_dir: Option<&Path>) -> Result<(), String> {
    let store = open_store(store_dir);
    let items = store
        .list_adapters()
        .map_err(|e| typed_error("io", &e, "Check the adapter store directory"))?;
    let rows: Vec<Value> = items
        .into_iter()
        .map(|(a, path)| {
            json!({
                "id": a.id,
                "domain": a.domain,
                "method": a.method,
                "endpoint_template": a.endpoint_template,
                "pagination": a.pagination,
                "vault_profile": a.auth.vault_profile,
                "secret_slots_count": a.auth.secret_slots.len(),
                "path": path.to_string_lossy(),
            })
        })
        .collect();
    println!(
        "{}",
        json!({
            "schema_version": 1,
            "store_dir": store.dir().to_string_lossy(),
            "count": rows.len(),
            "adapters": rows,
        })
    );
    Ok(())
}

fn run_show(id: &str, store_dir: Option<&Path>, raw: bool) -> Result<(), String> {
    let store = open_store(store_dir);
    let (adapter, path) = store.load_adapter(id).map_err(|e| {
        typed_error(
            "invalid_arguments",
            &e,
            "Run `rscr adapter list` to inspect available adapters",
        )
    })?;
    if raw {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| typed_error("io", &e.to_string(), "Check file permissions"))?;
        print!("{text}");
        return Ok(());
    }
    println!(
        "{}",
        json!({
            "schema_version": 1,
            "path": path.to_string_lossy(),
            "adapter": adapter,
        })
    );
    Ok(())
}

fn run_check(
    id: &str,
    url_override: Option<&str>,
    vault_profile: Option<&str>,
    vault_path: Option<&Path>,
    store_dir: Option<&Path>,
    direct: bool,
    timeout_secs: u64,
) -> Result<(), String> {
    let store = open_store(store_dir);
    let (adapter, _) = store.load_adapter(id).map_err(|e| {
        typed_error(
            "invalid_arguments",
            &e,
            "Run `rscr adapter list` to inspect available adapters",
        )
    })?;
    let target_url = url_override
        .unwrap_or(&adapter.endpoint_template)
        .to_owned();
    let resolved_auth =
        resolve_vault_auth_if_needed(&adapter, vault_profile, vault_path, &target_url)?;
    let extra_headers = resolved_auth
        .as_ref()
        .map(|a| a.headers.clone())
        .unwrap_or_default();

    let client = build_http_client(direct, timeout_secs)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| typed_error("runtime", &e.to_string(), "Retry"))?;

    let res = rt.block_on(execute_adapter(
        &client,
        &adapter,
        &AdapterRunOptions {
            target_url: Some(target_url),
            max_pages: 1,
            extra_headers,
        },
    ));

    match res {
        Ok(ok) => {
            let mut doc = json!({
                "schema_version": 1,
                "ok": true,
                "adapter_id": ok.adapter_id,
                "final_url": ok.final_url,
                "items_count": ok.items.len(),
            });
            if let Some(ref auth) = resolved_auth {
                auth.redact_json(&mut doc);
            }
            println!("{doc}");
            Ok(())
        }
        Err(broken) => {
            let mut doc = json!({
                "schema_version": 1,
                "ok": false,
                "adapter_broken": broken,
            });
            if let Some(ref auth) = resolved_auth {
                auth.redact_json(&mut doc);
            }
            println!("{doc}");
            Err(adapter_broken_error(&broken))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_execute(
    target: &str,
    explicit_adapter: Option<&str>,
    max_pages: usize,
    format: AdapterRunFormat,
    out_path: Option<&Path>,
    vault_profile: Option<&str>,
    vault_path: Option<&Path>,
    store_dir: Option<&Path>,
    allow_fallback: bool,
    fallback_url: Option<&str>,
    direct: bool,
    timeout_secs: u64,
) -> Result<(), String> {
    let store = open_store(store_dir);
    let target_is_url = target.starts_with("http://") || target.starts_with("https://");

    let (adapter, run_url) = if let Some(id) = explicit_adapter {
        let (a, _) = store.load_adapter(id).map_err(|e| {
            typed_error(
                "invalid_arguments",
                &e,
                "Run `rscr adapter list` to inspect available adapters",
            )
        })?;
        let u = if target_is_url {
            target.to_owned()
        } else {
            a.endpoint_template.clone()
        };
        (a, u)
    } else if target_is_url {
        let (a, _) = store
            .find_for_url(target)
            .map_err(|e| typed_error("io", &e, "Check adapter store"))?
            .ok_or_else(|| {
                typed_error(
                    "invalid_arguments",
                    &format!("no learned adapter matches URL '{target}'"),
                    "Learn one with `rscr adapter learn --har <session.har>` or pass `--adapter <ID>`",
                )
            })?;
        (a, target.to_owned())
    } else {
        let (a, _) = store.load_adapter(target).map_err(|e| {
            typed_error(
                "invalid_arguments",
                &e,
                "Pass a saved adapter ID or an http(s):// URL",
            )
        })?;
        let u = a.endpoint_template.clone();
        (a, u)
    };

    let resolved_auth =
        resolve_vault_auth_if_needed(&adapter, vault_profile, vault_path, &run_url)?;
    let extra_headers = resolved_auth
        .as_ref()
        .map(|a| a.headers.clone())
        .unwrap_or_default();

    let client = build_http_client(direct, timeout_secs)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| typed_error("runtime", &e.to_string(), "Retry"))?;

    let exec_res = rt.block_on(execute_adapter(
        &client,
        &adapter,
        &AdapterRunOptions {
            target_url: Some(run_url.clone()),
            max_pages: max_pages.max(1),
            extra_headers,
        },
    ));

    match exec_res {
        Ok(mut ok) => {
            if let Some(ref auth) = resolved_auth {
                ok.markdown = auth.redact_text(&ok.markdown);
            }
            let rendered = match format {
                AdapterRunFormat::Md => ok.markdown.clone(),
                AdapterRunFormat::Json => {
                    let mut doc = json!({
                        "schema_version": 1,
                        "mode": "adapter",
                        "fallback_used": false,
                        "adapter_id": ok.adapter_id,
                        "final_url": ok.final_url,
                        "pages_fetched": ok.pages_fetched,
                        "items_count": ok.items.len(),
                        "items": ok.items,
                        "markdown": ok.markdown,
                    });
                    if let Some(ref auth) = resolved_auth {
                        auth.redact_json(&mut doc);
                    }
                    doc.to_string()
                }
            };
            emit_or_save(&rendered, out_path)
        }
        Err(broken) => {
            if !allow_fallback {
                return Err(adapter_broken_error(&broken));
            }
            let fb_url = fallback_url.unwrap_or(&run_url).to_owned();
            let mut req = HttpRequest::get(fb_url.clone());
            if let Some(ref auth) = resolved_auth {
                req = auth.apply_to_http_request(req);
            }
            let fb_resp = rt.block_on(client.request(req)).map_err(|e| {
                typed_error(
                    e.kind.as_str(),
                    &format!(
                        "adapter broke ({}) and fallback fetch failed: {}",
                        broken.reason, e.message
                    ),
                    "Inspect the fallback URL or re-learn the adapter",
                )
            })?;
            let raw_body = String::from_utf8_lossy(&fb_resp.body).into_owned();
            let fb_markdown = match extract_html(
                &raw_body,
                ExtractOptions {
                    page_url: Some(&fb_url),
                    ..Default::default()
                },
            ) {
                Ok(page) if !page.markdown.trim().is_empty() => page.markdown,
                _ => raw_body,
            };
            let fb_markdown = match &resolved_auth {
                Some(auth) => auth.redact_text(&fb_markdown),
                None => fb_markdown,
            };
            let rendered = match format {
                AdapterRunFormat::Md => format!(
                    "<!-- adapter '{}' drifted ({}); fell back to {} -->\n\n{}",
                    broken.adapter_id, broken.reason, fb_url, fb_markdown
                ),
                AdapterRunFormat::Json => {
                    let mut doc = json!({
                        "schema_version": 1,
                        "mode": "fallback_http",
                        "fallback_used": true,
                        "adapter_broken": broken,
                        "fallback_url": fb_url,
                        "fallback_status": fb_resp.status,
                        "markdown": fb_markdown,
                    });
                    if let Some(ref auth) = resolved_auth {
                        auth.redact_json(&mut doc);
                    }
                    doc.to_string()
                }
            };
            emit_or_save(&rendered, out_path)
        }
    }
}

fn emit_or_save(content: &str, out_path: Option<&Path>) -> Result<(), String> {
    if let Some(path) = out_path {
        std::fs::write(path, content).map_err(|e| {
            typed_error(
                "io",
                &format!("writing {}: {e}", path.display()),
                "Check path",
            )
        })?;
        println!(
            "{}",
            json!({
                "schema_version": 1,
                "saved_to": path.to_string_lossy(),
                "bytes": content.len(),
                "lines": content.lines().count(),
            })
        );
    } else {
        println!("{content}");
    }
    Ok(())
}

fn run_remove(id: &str, store_dir: Option<&Path>) -> Result<(), String> {
    let store = open_store(store_dir);
    let removed = store.remove_adapter(id).map_err(|e| {
        typed_error(
            "invalid_arguments",
            &e,
            "Run `rscr adapter list` to inspect available adapters",
        )
    })?;
    println!(
        "{}",
        json!({
            "schema_version": 1,
            "status": "removed",
            "adapter_id": id,
            "removed_path": removed.to_string_lossy(),
        })
    );
    Ok(())
}
