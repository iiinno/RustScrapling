//! `rustscrapling auth` CLI subcommands (Issue #122 M1, D-063).
//!
//! Never prints or persists cookie values. `auth login` launches Chrome for
//! Testing interactively **without** `--remote-debugging-*` or automation
//! switches so credentials, 2FA, and passkeys remain inside the browser.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use rustscrapling_browser::installed::installed_chrome;
use rustscrapling_fetch::auth::{
    build_manual_login_args, daemon_auth_enabled, normalize_session_name, AuthProvider, AuthStore,
    DEFAULT_AUTH_SESSION,
};
use rustscrapling_http::{HandoffCookie, SessionHandoffJar};
use serde_json::{json, Value};

/// Default filename for the atomic `0600` HITL session handoff jar under `<auth_root>`.
pub(crate) const DEFAULT_HANDOFF_JAR_FILENAME: &str = "handoff_jar.json";

/// Optional environment variable overriding the default HITL handoff jar path.
pub(crate) const HANDOFF_JAR_ENV: &str = "RUSTSCRAPLING_HANDOFF_JAR";

/// Maximum cookie import file size accepted by `rscr auth handoff --import-cookies` (16 MiB).
const MAX_COOKIE_IMPORT_BYTES: u64 = 16 * 1024 * 1024;

/// Resolve the default persisted `0600` handoff jar path (`RUSTSCRAPLING_HANDOFF_JAR`
/// or `<auth_root>/handoff_jar.json`).
pub(crate) fn default_handoff_jar_path() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var(HANDOFF_JAR_ENV) {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    AuthStore::open_default()
        .ok()
        .map(|store| store.root().join(DEFAULT_HANDOFF_JAR_FILENAME))
}

#[derive(Subcommand)]
pub enum AuthAction {
    /// Open dedicated auth Chrome without CDP so you can sign in interactively.
    Login {
        /// Provider (`google`, `microsoft`, `github`, `apple`) or an https:// login URL.
        target: String,
        /// Auth session name (default: `default`; distinct from tuning `--profile`).
        #[arg(long, default_value = DEFAULT_AUTH_SESSION)]
        session: String,
        /// Chrome `--password-store` backend (OS keyring by default).
        #[arg(long)]
        password_store: Option<String>,
        /// Allow `--password-store=basic` on headless servers without an OS keyring.
        #[arg(long)]
        allow_plain_store: bool,
        /// Override path to the Chrome for Testing executable.
        #[arg(long)]
        executable_path: Option<PathBuf>,
        /// Print the non-CDP launch plan as JSON without spawning Chrome.
        #[arg(long)]
        dry_run: bool,
    },
    /// Human-in-the-loop session handoff: import authorized cookies into an atomic 0600 jar, check status/expiry, or launch headed auth Chrome.
    Handoff {
        /// Target https:// (or http://) URL to authenticate, import cookies for, or inspect.
        url: Option<String>,
        /// Path to the atomic 0600 SessionHandoffJar file (default: `<auth_root>/handoff_jar.json` or `RUSTSCRAPLING_HANDOFF_JAR`).
        #[arg(long, value_name = "PATH")]
        jar: Option<PathBuf>,
        /// Session TTL in seconds when storing cookies (default: 1800).
        #[arg(long, default_value_t = 1800, value_name = "SECS")]
        ttl: u64,
        /// Import user-authorized cookies from a JSON, Netscape cookies.txt, or Set-Cookie file into the 0600 handoff jar.
        #[arg(long, value_name = "FILE")]
        import_cookies: Option<PathBuf>,
        /// Inspect handoff jar status and expiry metadata (never prints raw cookie values).
        #[arg(long)]
        status: bool,
        /// Auth session name when launching headed Chrome interactively (default: `default`).
        #[arg(long, default_value = DEFAULT_AUTH_SESSION)]
        session: String,
        /// Chrome `--password-store` backend (OS keyring by default).
        #[arg(long)]
        password_store: Option<String>,
        /// Allow `--password-store=basic` on headless servers without an OS keyring.
        #[arg(long)]
        allow_plain_store: bool,
        /// Override path to the Chrome for Testing executable.
        #[arg(long)]
        executable_path: Option<PathBuf>,
        /// Print the non-CDP headed handoff plan as JSON without spawning Chrome.
        #[arg(long)]
        dry_run: bool,
    },
    /// Explicitly allow a domain to use the dedicated auth session.
    Add {
        /// Registrable domain name (e.g. `notion.so`).
        domain: String,
        /// Optional SSO provider (`google`, `microsoft`, `github`, `apple`).
        #[arg(long)]
        via: Option<String>,
        /// Auth session name (default: `default`).
        #[arg(long, default_value = DEFAULT_AUTH_SESSION)]
        session: String,
        /// Preferred account email when multiple provider accounts are signed in.
        #[arg(long)]
        account: Option<String>,
    },
    /// Show auth grant status and earliest cookie expiry (never cookie values).
    Status {
        /// Optional single domain filter.
        domain: Option<String>,
        /// Optional session filter.
        #[arg(long)]
        session: Option<String>,
    },
    /// List auth sessions and explicitly granted domains.
    List,
    /// Revoke a domain's authentication grant.
    Remove {
        /// Domain name to revoke.
        domain: String,
    },
    /// Delete a session's auth browser profile and revoke its grants.
    Logout {
        /// Auth session name to delete (default: `default`).
        #[arg(long, default_value = DEFAULT_AUTH_SESSION)]
        session: String,
    },
    /// Manage Read-Only Auth Vault profiles, encrypted local credentials, and audit logs.
    Vault {
        #[command(subcommand)]
        action: crate::vault::VaultAction,
    },
}

pub(crate) fn resolve_cft_binary(override_path: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = override_path {
        return Ok(path);
    }
    if let Ok(env_path) = std::env::var("RUSTSCRAPLING_CHROME_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if let Some(path) = installed_chrome() {
        return Ok(path);
    }
    Err("Chrome for Testing is not installed (D-063). Run `rustscrapling install chrome` or pass --executable-path.".to_owned())
}

pub fn run(action: AuthAction, no_input: bool) -> Result<(), String> {
    if let AuthAction::Vault { action } = action {
        return crate::vault::run(action, no_input);
    }
    let store =
        AuthStore::open_default().map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
    match action {
        AuthAction::Vault { .. } => unreachable!(),
        AuthAction::Handoff {
            url,
            jar,
            ttl,
            import_cookies,
            status,
            session,
            password_store,
            allow_plain_store,
            executable_path,
            dry_run,
        } => {
            let jar_path = jar
                .or_else(default_handoff_jar_path)
                .unwrap_or_else(|| store.root().join(DEFAULT_HANDOFF_JAR_FILENAME));
            if status {
                let payload = inspect_handoff_jar_status(&jar_path, url.as_deref())?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|e| format!("formatting auth handoff status: {e}"))?
                );
                return Ok(());
            }

            let target_url = url.ok_or_else(|| {
                "auth handoff requires a target <URL> (or pass --status to inspect the handoff jar)"
                    .to_owned()
            })?;
            let parsed_url = url::Url::parse(&target_url).map_err(|_| {
                format!("invalid handoff URL '{target_url}' (expected http:// or https:// URL)")
            })?;
            if !matches!(parsed_url.scheme(), "http" | "https") || parsed_url.host_str().is_none() {
                return Err(format!(
                    "invalid handoff URL '{target_url}' (expected http:// or https:// URL with host)"
                ));
            }

            if let Some(cookie_file) = import_cookies {
                let payload = import_cookies_into_handoff_jar(
                    &target_url,
                    &parsed_url,
                    &cookie_file,
                    &jar_path,
                    ttl.max(1),
                )?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|e| format!("formatting auth handoff import result: {e}"))?
                );
                return Ok(());
            }

            let clean_session = normalize_session_name(&session)
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            if !dry_run {
                crate::batch_explain::require_interactive_auth_login(
                    no_input,
                    &target_url,
                    &clean_session,
                )?;
            }
            let profile_dir = store
                .ensure_profile_dir(&clean_session)
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let effective_store = password_store.as_deref().or(if allow_plain_store {
                Some("basic")
            } else {
                None
            });
            let args = build_manual_login_args(
                &profile_dir,
                &target_url,
                effective_store,
                allow_plain_store,
            )
            .map_err(|e| format!("{}: {} ({})", e.kind.as_str(), e.message, e.hint))?;

            if allow_plain_store && effective_store == Some("basic") {
                eprintln!(
                    "warning: --allow-plain-store enabled; cookies will use Chrome's basic fixed-key store instead of the OS keyring"
                );
            }

            let import_hint = format!(
                "After signing in or completing verification, export cookies and run: rscr auth handoff {} --import-cookies <file> --jar {}",
                target_url,
                jar_path.display()
            );

            if dry_run {
                let binary = resolve_cft_binary(executable_path).ok();
                let payload = json!({
                    "schema_version": 1,
                    "action": "handoff",
                    "dry_run": true,
                    "url": target_url,
                    "session": clean_session,
                    "jar_path": jar_path,
                    "ttl_secs": ttl.max(1),
                    "profile_dir": profile_dir,
                    "cdp_enabled": false,
                    "chrome_binary": binary,
                    "args": args,
                    "next_step": import_hint,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|e| format!("formatting auth handoff plan: {e}"))?
                );
                return Ok(());
            }

            let _ = crate::daemon::try_release_auth_profile(&clean_session);
            let _lock = store
                .try_lock_profile(&clean_session)
                .map_err(|e| format!("{}: {} ({})", e.kind.as_str(), e.message, e.hint))?;
            let binary = resolve_cft_binary(executable_path)?;
            let status = Command::new(&binary)
                .args(&args)
                .status()
                .map_err(|e| format!("launching {}: {e}", binary.display()))?;
            let payload = json!({
                "schema_version": 1,
                "action": "handoff",
                "url": target_url,
                "session": clean_session,
                "jar_path": jar_path,
                "ttl_secs": ttl.max(1),
                "profile_dir": profile_dir,
                "cdp_enabled": false,
                "exit_code": status.code(),
                "completed": status.success(),
                "next_step": import_hint,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("formatting auth handoff result: {e}"))?
            );
            Ok(())
        }
        AuthAction::Login {
            target,
            session,
            password_store,
            allow_plain_store,
            executable_path,
            dry_run,
        } => {
            let clean_session = normalize_session_name(&session)
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            if !dry_run {
                crate::batch_explain::require_interactive_auth_login(
                    no_input,
                    &target,
                    &clean_session,
                )?;
            }
            let (provider_label, login_url) = match AuthProvider::parse(&target) {
                Some(p) => (Some(p.as_str().to_owned()), p.login_url().to_owned()),
                None => (None, target.clone()),
            };
            let profile_dir = store
                .ensure_profile_dir(&clean_session)
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let effective_store = password_store.as_deref().or(if allow_plain_store {
                Some("basic")
            } else {
                None
            });
            let args = build_manual_login_args(
                &profile_dir,
                &login_url,
                effective_store,
                allow_plain_store,
            )
            .map_err(|e| format!("{}: {} ({})", e.kind.as_str(), e.message, e.hint))?;

            if allow_plain_store && effective_store == Some("basic") {
                eprintln!(
                    "warning: --allow-plain-store enabled; cookies will use Chrome's basic fixed-key store instead of the OS keyring"
                );
            }

            if dry_run {
                let binary = resolve_cft_binary(executable_path).ok();
                let payload = json!({
                    "schema_version": 1,
                    "dry_run": true,
                    "session": clean_session,
                    "provider": provider_label,
                    "login_url": login_url,
                    "profile_dir": profile_dir,
                    "cdp_enabled": false,
                    "chrome_binary": binary,
                    "args": args,
                    "daemon_auth_enabled": daemon_auth_enabled(),
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|e| format!("formatting auth login plan: {e}"))?
                );
                return Ok(());
            }

            let _ = crate::daemon::try_release_auth_profile(&clean_session);
            let _lock = store
                .try_lock_profile(&clean_session)
                .map_err(|e| format!("{}: {} ({})", e.kind.as_str(), e.message, e.hint))?;
            let binary = resolve_cft_binary(executable_path)?;
            let status = Command::new(&binary)
                .args(&args)
                .status()
                .map_err(|e| format!("launching {}: {e}", binary.display()))?;
            let payload = json!({
                "schema_version": 1,
                "session": clean_session,
                "provider": provider_label,
                "login_url": login_url,
                "profile_dir": profile_dir,
                "cdp_enabled": false,
                "exit_code": status.code(),
                "completed": status.success(),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("formatting auth login result: {e}"))?
            );
            Ok(())
        }
        AuthAction::Add {
            domain,
            via,
            session,
            account,
        } => {
            let provider = match via.as_deref() {
                Some(raw) => Some(AuthProvider::parse(raw).ok_or_else(|| {
                    format!("unknown SSO provider '{raw}' (expected google, microsoft, github, or apple)")
                })?),
                None => None,
            };
            let _ = crate::daemon::try_release_auth_profile(&session);
            store
                .ensure_profile_dir(&session)
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let grant = store
                .grant_domain(&domain, &session, provider, account.as_deref())
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let payload = json!({
                "schema_version": 1,
                "grant": grant,
                "daemon_auth_enabled": daemon_auth_enabled(),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("formatting auth add result: {e}"))?
            );
            Ok(())
        }
        AuthAction::Status { domain, session } => {
            let mut grants = if let Some(dom) = domain {
                store
                    .get_grant(&dom)
                    .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?
                    .into_iter()
                    .collect()
            } else {
                store
                    .list_grants()
                    .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?
            };
            if let Some(sess) = session {
                let clean = normalize_session_name(&sess)
                    .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
                grants.retain(|g| g.session == clean);
            }
            let payload = json!({
                "schema_version": 1,
                "auth_root": store.root(),
                "daemon_auth_enabled": daemon_auth_enabled(),
                "grants": grants,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("formatting auth status: {e}"))?
            );
            Ok(())
        }
        AuthAction::List => {
            let sessions = store
                .list_sessions()
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let grants = store
                .list_grants()
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let payload = json!({
                "schema_version": 1,
                "auth_root": store.root(),
                "daemon_auth_enabled": daemon_auth_enabled(),
                "sessions": sessions,
                "grants": grants,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("formatting auth list: {e}"))?
            );
            Ok(())
        }
        AuthAction::Remove { domain } => {
            let removed = store
                .remove_domain(&domain)
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let payload = json!({
                "schema_version": 1,
                "domain": domain,
                "removed": removed,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("formatting auth remove result: {e}"))?
            );
            Ok(())
        }
        AuthAction::Logout { session } => {
            let clean = normalize_session_name(&session)
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let (removed_profile, revoked_grants) = store
                .logout_session(&clean)
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
            let payload = json!({
                "schema_version": 1,
                "session": clean,
                "removed_profile": removed_profile,
                "revoked_grants": revoked_grants,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("formatting auth logout result: {e}"))?
            );
            Ok(())
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Inspect a persisted `0600` [`SessionHandoffJar`] file and return status +
/// expiry metadata. **Strictly never includes raw cookie values.**
pub(crate) fn inspect_handoff_jar_status(
    jar_path: &Path,
    filter_url: Option<&str>,
) -> Result<Value, String> {
    let parsed_filter = match filter_url {
        Some(raw) => {
            let parsed = url::Url::parse(raw).map_err(|_| {
                format!("invalid handoff URL '{raw}' (expected http:// or https:// URL)")
            })?;
            Some(parsed)
        }
        None => None,
    };

    match std::fs::symlink_metadata(jar_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({
                "schema_version": 1,
                "action": "status",
                "jar_path": jar_path,
                "exists": false,
                "active_origins": 0,
                "matching_url": filter_url,
                "has_active_session": false,
                "origins": [],
            }));
        }
        Err(err) => {
            return Err(format!(
                "inspecting handoff jar {}: {err}",
                jar_path.display()
            ));
        }
        Ok(_) => {}
    }

    // Load via SessionHandoffJar::load_from_path first so symlink refusal,
    // size bounds, and schema validation are strictly enforced.
    let jar = SessionHandoffJar::load_from_path(jar_path)
        .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
    let has_active_session = parsed_filter
        .as_ref()
        .is_some_and(|u| jar.has_active_session(u));

    let raw_bytes = std::fs::read(jar_path)
        .map_err(|e| format!("reading handoff jar {}: {e}", jar_path.display()))?;
    let raw_json: Value = serde_json::from_slice(&raw_bytes)
        .map_err(|e| format!("parsing handoff jar {}: {e}", jar_path.display()))?;
    let now = now_unix_secs();

    let mut origins_summary = Vec::new();
    if let Some(origins) = raw_json.get("origins").and_then(Value::as_array) {
        for origin in origins {
            let host = origin
                .get("host")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(ref filter) = parsed_filter {
                if let Some(filter_host) = filter.host_str() {
                    let fh = filter_host.to_ascii_lowercase();
                    let oh = host.to_ascii_lowercase();
                    if fh != oh && !fh.ends_with(&format!(".{oh}")) {
                        continue;
                    }
                }
            }
            let expires_at = origin
                .get("expires_at_unix_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let remaining_secs = expires_at.saturating_sub(now);
            let expired = expires_at <= now;
            // Collect ONLY cookie names and count — NEVER cookie values.
            let cookie_names: Vec<String> = origin
                .get("cookies")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.get("name").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            origins_summary.push(json!({
                "https": origin.get("https").and_then(Value::as_bool).unwrap_or(true),
                "host": host,
                "port": origin.get("port").and_then(Value::as_u64).unwrap_or(443),
                "cookie_count": cookie_names.len(),
                "cookie_names": cookie_names,
                "expires_at_unix_secs": expires_at,
                "remaining_secs": remaining_secs,
                "expired": expired,
            }));
        }
    }

    Ok(json!({
        "schema_version": 1,
        "action": "status",
        "jar_path": jar_path,
        "exists": true,
        "active_origins": jar.len(),
        "matching_url": filter_url,
        "has_active_session": has_active_session,
        "origins": origins_summary,
    }))
}

/// Import user-authorized cookies from `cookie_file` into the atomic `0600`
/// handoff jar at `jar_path`. **Never returns or prints raw cookie values.**
pub(crate) fn import_cookies_into_handoff_jar(
    target_url: &str,
    parsed_url: &url::Url,
    cookie_file: &Path,
    jar_path: &Path,
    ttl_secs: u64,
) -> Result<Value, String> {
    let meta = std::fs::metadata(cookie_file)
        .map_err(|e| format!("reading cookie file {}: {e}", cookie_file.display()))?;
    if meta.len() > MAX_COOKIE_IMPORT_BYTES {
        return Err(format!(
            "cookie file {} exceeds {} byte limit",
            cookie_file.display(),
            MAX_COOKIE_IMPORT_BYTES
        ));
    }
    let raw = std::fs::read_to_string(cookie_file)
        .map_err(|e| format!("reading cookie file {}: {e}", cookie_file.display()))?;
    let cookies = parse_cookies_text(&raw, parsed_url)?;
    if cookies.is_empty() {
        return Err(format!(
            "no valid cookies found in {} for {target_url}",
            cookie_file.display()
        ));
    }
    let cookie_names: Vec<String> = cookies.iter().map(|c| c.name.clone()).collect();

    let jar = SessionHandoffJar::load_or_default(jar_path)
        .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
    let imported = jar
        .ingest_browser_cookies(
            target_url,
            None,
            cookies,
            Some(Duration::from_secs(ttl_secs.max(1))),
        )
        .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
    if imported == 0 {
        return Err(format!(
            "none of the cookies in {} matched domain '{}' or all were already expired",
            cookie_file.display(),
            parsed_url.host_str().unwrap_or_default()
        ));
    }
    let saved_origins = jar
        .save_to_path(jar_path)
        .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;

    Ok(json!({
        "schema_version": 1,
        "action": "import_cookies",
        "url": target_url,
        "jar_path": jar_path,
        "imported_cookies": imported,
        "active_origins": saved_origins,
        "ttl_secs": ttl_secs.max(1),
        "cookie_names": cookie_names,
    }))
}

/// Parse user-exported cookies from JSON (Chrome/Playwright/Cookie-Editor array
/// or `{"cookies":[...]}`), Netscape `cookies.txt`, or `Set-Cookie` lines.
pub(crate) fn parse_cookies_text(
    raw: &str,
    target_url: &url::Url,
) -> Result<Vec<HandoffCookie>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let default_host = target_url.host_str().unwrap_or_default();

    // 1. JSON array or object with `"cookies"` array.
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let items = if let Some(arr) = val.as_array() {
                Some(arr.as_slice())
            } else {
                val.get("cookies")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
            };
            if let Some(arr) = items {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(obj) = item.as_object() else {
                        continue;
                    };
                    let Some(name) = obj.get("name").and_then(Value::as_str).map(str::trim) else {
                        continue;
                    };
                    let Some(value) = obj.get("value").and_then(Value::as_str) else {
                        continue;
                    };
                    if name.is_empty() {
                        continue;
                    }
                    let domain = obj
                        .get("domain")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(default_host);
                    let mut cookie = HandoffCookie::new(name, value, domain);
                    if let Some(inc) = obj.get("include_subdomains").and_then(Value::as_bool) {
                        cookie = cookie.with_subdomains(inc);
                    }
                    if let Some(path) = obj.get("path").and_then(Value::as_str) {
                        cookie = cookie.with_path(path);
                    }
                    if let Some(secure) = obj.get("secure").and_then(Value::as_bool) {
                        cookie = cookie.with_secure(secure);
                    }
                    if let Some(http_only) = obj
                        .get("http_only")
                        .or_else(|| obj.get("httpOnly"))
                        .and_then(Value::as_bool)
                    {
                        cookie = cookie.with_http_only(http_only);
                    }
                    let exp = obj
                        .get("expires_unix_secs")
                        .or_else(|| obj.get("expirationDate"))
                        .or_else(|| obj.get("expires"))
                        .and_then(|v| {
                            v.as_u64()
                                .or_else(|| v.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))
                        });
                    if let Some(ts) = exp.filter(|&ts| ts > 0) {
                        cookie = cookie.with_expires_unix_secs(ts);
                    }
                    out.push(cookie);
                }
                return Ok(out);
            }
        }
    }

    // 2. Netscape cookies.txt (7 tab-separated columns) or Set-Cookie header lines.
    let mut out = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() || (line.starts_with('#') && !line.starts_with("#HttpOnly_")) {
            continue;
        }
        let (http_only_prefix, netscape_line) = if let Some(rest) = line.strip_prefix("#HttpOnly_")
        {
            (true, rest)
        } else {
            (false, line)
        };
        let cols: Vec<&str> = netscape_line.split('\t').collect();
        if cols.len() >= 7 {
            let domain = cols[0].trim();
            let include_subdomains = cols[1].trim().eq_ignore_ascii_case("true");
            let path = cols[2].trim();
            let secure = cols[3].trim().eq_ignore_ascii_case("true");
            let expires = cols[4].trim().parse::<u64>().ok().filter(|&ts| ts > 0);
            let name = cols[5].trim();
            let value = cols[6];
            if !name.is_empty() {
                let mut cookie = HandoffCookie::new(name, value, domain)
                    .with_subdomains(include_subdomains || domain.starts_with('.'))
                    .with_path(path)
                    .with_secure(secure)
                    .with_http_only(http_only_prefix);
                if let Some(ts) = expires {
                    cookie = cookie.with_expires_unix_secs(ts);
                }
                out.push(cookie);
            }
            continue;
        }

        // Fallback: `Set-Cookie: name=value; ...` or raw `name=value; ...` line.
        let header_val = line
            .strip_prefix("Set-Cookie:")
            .or_else(|| line.strip_prefix("set-cookie:"))
            .unwrap_or(line)
            .trim();
        if let Some(cookie) = HandoffCookie::parse_set_cookie(header_val, target_url) {
            out.push(cookie);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l7_05_auth_handoff_import_and_status_never_leak_cookie_values() {
        let root =
            std::env::temp_dir().join(format!("rs-l7-05-auth-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let jar_path = root.join("handoff_jar.json");
        let cookie_file = root.join("cookies.json");
        let secret_val = "super_secret_session_value_99999";
        let cookies_json = json!([
            {
                "name": "session_id",
                "value": secret_val,
                "domain": ".example.com",
                "path": "/",
                "secure": true,
                "httpOnly": true
            },
            {
                "name": "cf_clearance",
                "value": "cf_secret_tok_88888",
                "domain": "app.example.com",
                "path": "/"
            }
        ]);
        std::fs::write(
            &cookie_file,
            serde_json::to_string_pretty(&cookies_json).unwrap(),
        )
        .unwrap();

        let target = "https://app.example.com/dashboard";
        let parsed = url::Url::parse(target).unwrap();

        // Status before import reports exists=false cleanly.
        let before = inspect_handoff_jar_status(&jar_path, Some(target)).unwrap();
        assert_eq!(before["exists"], false);
        assert_eq!(before["has_active_session"], false);

        // Import writes atomic 0600 jar and never prints secret values.
        let imported =
            import_cookies_into_handoff_jar(target, &parsed, &cookie_file, &jar_path, 900).unwrap();
        let imported_str = imported.to_string();
        assert_eq!(imported["imported_cookies"], 2);
        assert!(!imported_str.contains(secret_val));
        assert!(!imported_str.contains("cf_secret_tok_88888"));
        assert!(imported_str.contains("session_id"));
        assert!(imported_str.contains("cf_clearance"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&jar_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "handoff jar must be persisted with 0600 permissions"
            );
        }

        // Status after import reports active session + cookie names, NEVER values.
        let after = inspect_handoff_jar_status(&jar_path, Some(target)).unwrap();
        let after_str = after.to_string();
        assert_eq!(after["exists"], true);
        assert_eq!(after["has_active_session"], true);
        assert!(!after_str.contains(secret_val));
        assert!(!after_str.contains("cf_secret_tok_88888"));
        assert!(after_str.contains("session_id"));
        assert!(after_str.contains("cf_clearance"));

        // Netscape cookies.txt format also parses cleanly.
        let netscape = "\
# Netscape HTTP Cookie File
#HttpOnly_.example.com\tTRUE\t/\tTRUE\t0\tauth_tok\tnetscape_secret_123
";
        let parsed_ns = parse_cookies_text(netscape, &parsed).unwrap();
        assert_eq!(parsed_ns.len(), 1);
        assert_eq!(parsed_ns[0].name, "auth_tok");
        assert!(parsed_ns[0].http_only);
        assert!(parsed_ns[0].secure);
        assert!(parsed_ns[0].include_subdomains);

        let _ = std::fs::remove_dir_all(&root);
    }
}
