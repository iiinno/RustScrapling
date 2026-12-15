//! `rustscrapling auth` CLI subcommands (Issue #122 M1, D-063).
//!
//! Never prints or persists cookie values. `auth login` launches Chrome for
//! Testing interactively **without** `--remote-debugging-*` or automation
//! switches so credentials, 2FA, and passkeys remain inside the browser.

use std::path::PathBuf;
use std::process::Command;

use clap::Subcommand;
use rustscrapling_browser::installed::installed_chrome;
use rustscrapling_fetch::auth::{
    build_manual_login_args, daemon_auth_enabled, normalize_session_name, AuthProvider, AuthStore,
    DEFAULT_AUTH_SESSION,
};
use serde_json::json;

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
