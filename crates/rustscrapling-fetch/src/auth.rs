//! Authenticated acquisition store, policy enforcement, and launch builders
//! (Issue #122 M1, D-063).
//!
//! Security invariants (§3.7):
//! - Dedicated Chrome for Testing profile at
//!   `$XDG_DATA_HOME/rustscrapling/auth/<session>/chrome/` (`0700` on Unix),
//!   never the user's daily browser profile and never `/tmp` by default.
//! - Domain grant allowlist at `$XDG_DATA_HOME/rustscrapling/auth/grants.json`
//!   (`0600` atomic write, symlink-refusing via [`crate::private_file`]).
//! - `auth login` launches Chrome **without** `--remote-debugging-*`,
//!   `--headless`, or automation flags so user credentials, 2FA, and passkeys
//!   stay strictly inside the interactive browser.
//! - Only `GET` and `HEAD` requests are permitted on authenticated fetches.
//! - Cookie **values** are never serialized into [`AuthMetadata`], `grants.json`,
//!   or error diagnostics; provider cookies (e.g. `accounts.google.com`) are
//!   never exported outside the auth browser profile.
//! - Daemon authentication is opt-in and **disabled** by default unless
//!   `RUSTSCRAPLING_AUTH_ENABLED=1` (D-063).

use crate::login_wall::{detect_login_wall, has_main_password_input};
use crate::private_file;
use crate::types::{FetchError, FetchErrorKind};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_select::css::css;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

/// Environment variable opting the daemon into authenticated profile usage (D-063).
pub const AUTH_ENABLED_ENV: &str = "RUSTSCRAPLING_AUTH_ENABLED";

/// Optional override for the auth storage root (defaults to
/// `$XDG_DATA_HOME/rustscrapling/auth` or `~/.local/share/rustscrapling/auth`).
pub const AUTH_DIR_ENV: &str = "RUSTSCRAPLING_AUTH_DIR";

/// Default auth session name (distinct from tuning `--profile`, D-062).
pub const DEFAULT_AUTH_SESSION: &str = "default";

const MAX_GRANTS_BYTES: u64 = 2 * 1024 * 1024;
const GRANTS_SCHEMA_VERSION: u32 = 1;

/// Supported first-class SSO identity providers (#122 §2).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthProvider {
    Google,
    Microsoft,
    Github,
    Apple,
}

impl AuthProvider {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "google" => Some(Self::Google),
            "microsoft" | "ms" => Some(Self::Microsoft),
            "github" => Some(Self::Github),
            "apple" => Some(Self::Apple),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Microsoft => "microsoft",
            Self::Github => "github",
            Self::Apple => "apple",
        }
    }

    pub fn login_url(self) -> &'static str {
        match self {
            Self::Google => "https://accounts.google.com/",
            Self::Microsoft => "https://login.microsoftonline.com/",
            Self::Github => "https://github.com/login",
            Self::Apple => "https://appleid.apple.com/",
        }
    }

    /// Provider hostnames allowed during interactive SSO transitions and
    /// strictly excluded from HTTP-tier cookie export (#122 §3.3–§3.4).
    pub fn domains(self) -> &'static [&'static str] {
        match self {
            Self::Google => &["accounts.google.com", "myaccount.google.com"],
            Self::Microsoft => &[
                "login.microsoftonline.com",
                "login.live.com",
                "account.microsoft.com",
            ],
            Self::Github => &["github.com"],
            Self::Apple => &["appleid.apple.com", "idmsa.apple.com"],
        }
    }

    pub fn all_provider_domains() -> &'static [&'static str] {
        &[
            "accounts.google.com",
            "myaccount.google.com",
            "login.microsoftonline.com",
            "login.live.com",
            "account.microsoft.com",
            "appleid.apple.com",
            "idmsa.apple.com",
        ]
    }
}

/// Optional `auth` section inside a site playbook (#122 §3.5).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybookAuthSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sso: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logged_in_check: Option<String>,
}

/// Cookie-value-free metadata attached to an authenticated [`crate::FetchResponse`]
/// (#122 §4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthMetadata {
    pub session: String,
    pub domain: String,
    pub cookies_sent: usize,
    pub refreshed: bool,
}

/// Explicit per-domain authentication grant persisted in `grants.json` (`0600`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthGrant {
    pub domain: String,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub granted_at_unix_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at_unix_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_cookie_expiry_unix_s: Option<u64>,
}

/// Minimal in-memory cookie representation used solely when filtering cookies
/// before HTTP injection. `Debug` redacts `value` so secrets never leak in logs.
#[derive(Clone, Eq, PartialEq)]
pub struct AuthCookie {
    pub domain: String,
    pub name: String,
    pub value: String,
    pub path: String,
    pub secure: bool,
    pub expires_unix_s: Option<u64>,
}

impl std::fmt::Debug for AuthCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthCookie")
            .field("domain", &self.domain)
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("expires_unix_s", &self.expires_unix_s)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GrantsFile {
    schema_version: u32,
    grants: Vec<AuthGrant>,
}

impl Default for GrantsFile {
    fn default() -> Self {
        Self {
            schema_version: GRANTS_SCHEMA_VERSION,
            grants: Vec::new(),
        }
    }
}

/// Advisory file lock guarding exclusive access to one auth Chrome profile.
#[derive(Debug)]
pub struct AuthProfileLock {
    _file: File,
    session: String,
}

impl AuthProfileLock {
    pub fn session(&self) -> &str {
        &self.session
    }
}

/// Persistent store for auth profiles (`0700`) and `grants.json` (`0600`).
#[derive(Debug, Clone)]
pub struct AuthStore {
    root: PathBuf,
}

impl AuthStore {
    /// Open an [`AuthStore`] at an explicit root directory.
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Resolve the default per-user auth root (`RUSTSCRAPLING_AUTH_DIR`,
    /// `$XDG_DATA_HOME/rustscrapling/auth`, or `~/.local/share/rustscrapling/auth`).
    pub fn open_default() -> Result<Self, FetchError> {
        Ok(Self::open(default_auth_root()?))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn grants_path(&self) -> PathBuf {
        self.root.join("grants.json")
    }

    /// Return `<root>/<session>/chrome` after validating `session`.
    pub fn profile_dir(&self, session: &str) -> Result<PathBuf, FetchError> {
        let clean = normalize_session_name(session)?;
        Ok(self.root.join(clean).join("chrome"))
    }

    /// Ensure the root (`0700`), `<session>` (`0700`), and `<session>/chrome`
    /// (`0700`) directories exist without following symlinks.
    pub fn ensure_profile_dir(&self, session: &str) -> Result<PathBuf, FetchError> {
        let clean = normalize_session_name(session)?;
        ensure_private_dir(&self.root)?;
        let session_dir = self.root.join(&clean);
        ensure_private_dir(&session_dir)?;
        let chrome_dir = session_dir.join("chrome");
        ensure_private_dir(&chrome_dir)?;
        Ok(chrome_dir)
    }

    /// Acquire a non-blocking exclusive lock on `<root>/<session>/profile.lock`.
    /// Returns [`FetchErrorKind::AuthBusy`] if another process holds the profile.
    pub fn try_lock_profile(&self, session: &str) -> Result<AuthProfileLock, FetchError> {
        let clean = normalize_session_name(session)?;
        ensure_private_dir(&self.root)?;
        let session_dir = self.root.join(&clean);
        ensure_private_dir(&session_dir)?;
        let lock_path = session_dir.join("profile.lock");
        reject_symlink(&lock_path)?;

        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&lock_path)
            .map_err(|e| auth_store_error(format!("opening lock {}: {e}", lock_path.display())))?;
        file.try_lock().map_err(|_| auth_busy_error(&clean))?;
        Ok(AuthProfileLock {
            _file: file,
            session: clean,
        })
    }

    fn load_grants_unlocked(&self) -> Result<GrantsFile, FetchError> {
        let path = self.grants_path();
        let Some(bytes) =
            private_file::read_no_follow(&path, MAX_GRANTS_BYTES).map_err(auth_store_error)?
        else {
            return Ok(GrantsFile::default());
        };
        serde_json::from_slice::<GrantsFile>(&bytes)
            .map_err(|e| auth_store_error(format!("parsing {}: {e}", path.display())))
    }

    fn save_grants_unlocked(&self, data: &GrantsFile) -> Result<(), FetchError> {
        ensure_private_dir(&self.root)?;
        let bytes = serde_json::to_vec_pretty(data)
            .map_err(|e| auth_store_error(format!("serializing grants.json: {e}")))?;
        private_file::write_atomic(&self.grants_path(), &bytes).map_err(auth_store_error)
    }

    /// Add or update an explicit domain grant (`rustscrapling auth add`).
    pub fn grant_domain(
        &self,
        domain: &str,
        session: &str,
        provider: Option<AuthProvider>,
        account: Option<&str>,
    ) -> Result<AuthGrant, FetchError> {
        let dom = normalize_domain(domain)?;
        let sess = normalize_session_name(session)?;
        let clean_account = account
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        ensure_private_dir(&self.root)?;
        let _lock = private_file::lock_exclusive(&self.grants_path()).map_err(auth_store_error)?;
        let mut data = self.load_grants_unlocked()?;
        let now = now_unix_s();
        let grant = AuthGrant {
            domain: dom.clone(),
            session: sess,
            provider: provider.map(|p| p.as_str().to_owned()),
            account: clean_account,
            granted_at_unix_s: now,
            last_success_at_unix_s: None,
            earliest_cookie_expiry_unix_s: None,
        };
        if let Some(existing) = data.grants.iter_mut().find(|g| g.domain == dom) {
            let prev_success = existing.last_success_at_unix_s;
            let prev_expiry = existing.earliest_cookie_expiry_unix_s;
            *existing = grant.clone();
            existing.last_success_at_unix_s = prev_success;
            existing.earliest_cookie_expiry_unix_s = prev_expiry;
        } else {
            data.grants.push(grant.clone());
            data.grants.sort_by(|a, b| a.domain.cmp(&b.domain));
        }
        self.save_grants_unlocked(&data)?;
        let saved = data
            .grants
            .into_iter()
            .find(|g| g.domain == dom)
            .unwrap_or(grant);
        Ok(saved)
    }

    /// Record a successful authenticated fetch timestamp and earliest cookie
    /// expiry (never stores any cookie value).
    pub fn record_success(
        &self,
        domain: &str,
        earliest_cookie_expiry_unix_s: Option<u64>,
    ) -> Result<bool, FetchError> {
        let dom = normalize_domain(domain)?;
        ensure_private_dir(&self.root)?;
        let _lock = private_file::lock_exclusive(&self.grants_path()).map_err(auth_store_error)?;
        let mut data = self.load_grants_unlocked()?;
        let Some(entry) = data.grants.iter_mut().find(|g| g.domain == dom) else {
            return Ok(false);
        };
        entry.last_success_at_unix_s = Some(now_unix_s());
        entry.earliest_cookie_expiry_unix_s = earliest_cookie_expiry_unix_s;
        self.save_grants_unlocked(&data)?;
        Ok(true)
    }

    /// Revoke a domain grant (`rustscrapling auth remove`).
    pub fn remove_domain(&self, domain: &str) -> Result<bool, FetchError> {
        let dom = normalize_domain(domain)?;
        if !self.grants_path().exists() {
            return Ok(false);
        }
        let _lock = private_file::lock_exclusive(&self.grants_path()).map_err(auth_store_error)?;
        let mut data = self.load_grants_unlocked()?;
        let before = data.grants.len();
        data.grants.retain(|g| g.domain != dom);
        let removed = data.grants.len() != before;
        if removed {
            self.save_grants_unlocked(&data)?;
        }
        Ok(removed)
    }

    /// List all explicit domain grants ordered alphabetically by domain.
    pub fn list_grants(&self) -> Result<Vec<AuthGrant>, FetchError> {
        let mut grants = self.load_grants_unlocked()?.grants;
        grants.sort_by(|a, b| a.domain.cmp(&b.domain));
        Ok(grants)
    }

    /// Return the grant matching `domain` (exact or parent registrable domain).
    pub fn get_grant(&self, domain: &str) -> Result<Option<AuthGrant>, FetchError> {
        let host = normalize_domain(domain)?;
        let grants = self.load_grants_unlocked()?.grants;
        let matched = grants
            .into_iter()
            .filter(|g| host_matches_domain(&host, &g.domain))
            .max_by_key(|g| g.domain.len());
        Ok(matched)
    }

    /// Return the matching grant for `url`, or `None` if the host is not granted.
    pub fn grant_for_url(&self, url: &str) -> Result<Option<AuthGrant>, FetchError> {
        let parsed = Url::parse(url).map_err(|e| {
            FetchError::new(
                FetchErrorKind::InvalidRequest,
                format!("invalid URL '{url}': {e}"),
                "Provide a valid http:// or https:// URL",
            )
        })?;
        let Some(host) = parsed.host_str() else {
            return Ok(None);
        };
        let host_clean = host.trim_end_matches('.').to_ascii_lowercase();
        let grants = self.load_grants_unlocked()?.grants;
        let matched = grants
            .into_iter()
            .filter(|g| host_matches_domain(&host_clean, &g.domain))
            .max_by_key(|g| g.domain.len());
        Ok(matched)
    }

    /// List known session directories present on disk (plus sessions referenced
    /// in `grants.json`).
    pub fn list_sessions(&self) -> Result<Vec<String>, FetchError> {
        let mut set = std::collections::BTreeSet::new();
        for g in self.load_grants_unlocked()?.grants {
            set.insert(g.session);
        }
        if self.root.is_dir() {
            let entries = std::fs::read_dir(&self.root)
                .map_err(|e| auth_store_error(format!("reading {}: {e}", self.root.display())))?;
            for entry in entries.flatten() {
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        if let Some(name) = entry.file_name().to_str() {
                            if normalize_session_name(name).is_ok() {
                                set.insert(name.to_owned());
                            }
                        }
                    }
                }
            }
        }
        Ok(set.into_iter().collect())
    }

    /// Remove a session's Chrome profile directory and revoke all grants bound
    /// to that session (`rustscrapling auth logout`).
    pub fn logout_session(&self, session: &str) -> Result<(bool, usize), FetchError> {
        let clean = normalize_session_name(session)?;
        let session_dir = self.root.join(&clean);
        reject_symlink(&session_dir)?;
        let removed_profile = if session_dir.exists() {
            std::fs::remove_dir_all(&session_dir).map_err(|e| {
                auth_store_error(format!("removing {}: {e}", session_dir.display()))
            })?;
            true
        } else {
            false
        };
        let mut revoked = 0usize;
        if self.grants_path().exists() {
            let _lock =
                private_file::lock_exclusive(&self.grants_path()).map_err(auth_store_error)?;
            let mut data = self.load_grants_unlocked()?;
            let before = data.grants.len();
            data.grants.retain(|g| g.session != clean);
            revoked = before.saturating_sub(data.grants.len());
            if revoked > 0 {
                self.save_grants_unlocked(&data)?;
            }
        }
        Ok((removed_profile, revoked))
    }
}

/// Whether daemon authenticated acquisition is opted in (`RUSTSCRAPLING_AUTH_ENABLED=1`).
/// Disabled by default per D-063 / Issue #122 §8.2.
pub fn daemon_auth_enabled() -> bool {
    std::env::var(AUTH_ENABLED_ENV).ok().is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Enforce that authenticated fetches only issue read-only `GET` or `HEAD`
/// requests (#122 §3.7).
pub fn enforce_read_only_method(method: &str) -> Result<(), FetchError> {
    if matches!(method.trim().to_ascii_uppercase().as_str(), "GET" | "HEAD") {
        Ok(())
    } else {
        Err(FetchError::new(
            FetchErrorKind::AuthScope,
            format!("authenticated fetch refuses non-read-only HTTP method '{method}'"),
            "Authenticated fetches are restricted to GET and HEAD to prevent unintended state changes",
        ))
    }
}

/// Verify that a top-level navigation in the auth browser stays inside the
/// granted domain or its configured SSO provider domains (#122 §3.4).
pub fn check_navigation_scope(grant: &AuthGrant, target_url: &str) -> Result<(), FetchError> {
    let parsed = Url::parse(target_url).map_err(|e| {
        auth_scope_error(
            &grant.domain,
            &format!("invalid redirect target '{target_url}': {e}"),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(auth_scope_error(
            &grant.domain,
            &format!("unsupported scheme '{}' in auth browser", parsed.scheme()),
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(auth_scope_error(
            &grant.domain,
            "missing host in navigation URL",
        ));
    };
    let clean_host = host.trim_end_matches('.').to_ascii_lowercase();
    if host_matches_domain(&clean_host, &grant.domain) {
        return Ok(());
    }
    if let Some(provider_name) = &grant.provider {
        if let Some(provider) = AuthProvider::parse(provider_name) {
            if provider
                .domains()
                .iter()
                .any(|pdom| host_matches_domain(&clean_host, pdom))
            {
                return Ok(());
            }
        }
    }
    Err(auth_scope_error(
        &grant.domain,
        &format!(
            "navigation to '{clean_host}' escapes granted auth scope '{}'",
            grant.domain
        ),
    ))
}

/// Enforce Issue #122 §8.4 (D-063): auto-select when exactly 1 account exists;
/// require explicit `--account` when multiple accounts are signed in.
pub fn select_account<'a>(
    available: &'a [String],
    requested: Option<&str>,
) -> Result<&'a str, FetchError> {
    if available.is_empty() {
        return Err(auth_required_error(
            "provider",
            DEFAULT_AUTH_SESSION,
            None,
            "no signed-in account found in auth session",
        ));
    }
    if let Some(want) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = available.iter().find(|a| a.eq_ignore_ascii_case(want)) {
            return Ok(found.as_str());
        }
        return Err(auth_consent_required_error(
            "provider",
            format!("requested account '{want}' is not signed in"),
            "Run `rustscrapling auth login <provider>` or choose an existing account with --account",
        ));
    }
    if available.len() == 1 {
        return Ok(available[0].as_str());
    }
    Err(auth_consent_required_error(
        "provider",
        format!(
            "multiple accounts ({}) are signed in; refusing to auto-pick",
            available.len()
        ),
        "Re-run with --account <email> to select which account to use",
    ))
}

/// Filter cookies extracted from the auth Chrome profile so ONLY cookies for
/// `grant.domain` are returned and provider cookies (Google/Microsoft/Apple)
/// NEVER leave the auth browser (#122 §3.3–§3.4).
pub fn filter_cookies_for_grant<'a>(
    grant: &AuthGrant,
    cookies: &'a [AuthCookie],
) -> Vec<&'a AuthCookie> {
    cookies
        .iter()
        .filter(|cookie| {
            let cdom = cookie
                .domain
                .trim()
                .trim_start_matches('.')
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if cdom.is_empty() {
                return false;
            }
            // Never export identity provider session cookies to HTTP tier.
            if AuthProvider::all_provider_domains()
                .iter()
                .any(|p| host_matches_domain(&cdom, p))
            {
                return false;
            }
            // Also block the grant's own SSO provider domain unless the grant
            // explicitly targets github.com itself without SSO via github.
            if let Some(pname) = &grant.provider {
                if let Some(provider) = AuthProvider::parse(pname) {
                    if provider
                        .domains()
                        .iter()
                        .any(|p| host_matches_domain(&cdom, p))
                        && !host_matches_domain(&grant.domain, &cdom)
                    {
                        return false;
                    }
                }
            }
            host_matches_domain(&grant.domain, &cdom) || host_matches_domain(&cdom, &grant.domain)
        })
        .collect()
}

/// Return the earliest cookie expiration timestamp (if any) without reading values.
pub fn earliest_cookie_expiry(cookies: &[&AuthCookie]) -> Option<u64> {
    cookies.iter().filter_map(|c| c.expires_unix_s).min()
}

/// Build Chrome launch arguments for interactive `auth login` (#122 §3.1–§3.2).
///
/// Guarantees:
/// - **Never** adds `--remote-debugging-*`, `--headless`, or automation flags.
/// - Refuses `--password-store=basic` unless `allow_plain_store` is true.
pub fn build_manual_login_args(
    profile_dir: &Path,
    target_url: &str,
    password_store: Option<&str>,
    allow_plain_store: bool,
) -> Result<Vec<String>, FetchError> {
    let parsed = Url::parse(target_url).map_err(|e| {
        FetchError::new(
            FetchErrorKind::InvalidRequest,
            format!("invalid login URL '{target_url}': {e}"),
            "Pass a provider name (google, microsoft, github, apple) or an https:// URL",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(FetchError::new(
            FetchErrorKind::InvalidRequest,
            format!(
                "login URL must use http or https, got '{}'",
                parsed.scheme()
            ),
            "Pass a provider name or an https:// URL",
        ));
    }

    let mut args = vec![
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
    ];
    if let Some(store) = password_store.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = store.to_ascii_lowercase();
        if lower == "basic" && !allow_plain_store {
            return Err(auth_store_error(
                "refusing --password-store=basic without explicit --allow-plain-store (OS keyring is required for auth profiles)",
            ));
        }
        if !matches!(
            lower.as_str(),
            "basic" | "detect" | "gnome-libsecret" | "kwallet" | "kwallet5" | "kwallet6"
        ) {
            return Err(FetchError::new(
                FetchErrorKind::InvalidRequest,
                format!("unsupported --password-store value '{store}'"),
                "Expected detect, gnome-libsecret, kwallet, kwallet5, kwallet6, or basic (with --allow-plain-store)",
            ));
        }
        args.push(format!("--password-store={lower}"));
    }
    args.push(parsed.to_string());
    Ok(args)
}

/// Evaluate whether an authenticated HTTP/Chrome response actually hit a login
/// wall (#122 §3.5), returning typed [`FetchErrorKind::AuthRequired`] instead
/// of returning a login page as article content.
pub fn check_authenticated_response(
    grant: &AuthGrant,
    status: u16,
    final_url: &str,
    html: &str,
    extracted_chars: usize,
    logged_in_selector: Option<&str>,
) -> Result<(), FetchError> {
    if let Some(sel_raw) = logged_in_selector.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(dom) = parse_html(html, &Html5Options::default()) {
            if let Ok(matches) = css(&dom, dom.root, sel_raw) {
                if matches.is_empty() {
                    return Err(auth_required_error(
                        &grant.domain,
                        &grant.session,
                        grant.provider.as_deref(),
                        format!(
                            "{} needs a fresh login (missing logged_in_check selector '{sel_raw}')",
                            grant.domain
                        ),
                    ));
                }
            }
        }
    }
    if matches!(status, 401 | 403) && has_main_password_input(html) {
        return Err(auth_required_error(
            &grant.domain,
            &grant.session,
            grant.provider.as_deref(),
            format!(
                "{} returned HTTP {status} with a password form",
                grant.domain
            ),
        ));
    }
    if status == 401 {
        return Err(auth_required_error(
            &grant.domain,
            &grant.session,
            grant.provider.as_deref(),
            format!("{} returned HTTP 401 Unauthorized", grant.domain),
        ));
    }
    if let Some(reason) = detect_login_wall(final_url, html, extracted_chars) {
        return Err(auth_required_error(
            &grant.domain,
            &grant.session,
            grant.provider.as_deref(),
            format!("{} needs a fresh login ({reason:?})", grant.domain),
        ));
    }
    Ok(())
}

/// Validate and normalize an auth session name (`[a-zA-Z0-9._-]`, 1..=64).
pub fn normalize_session_name(raw: &str) -> Result<String, FetchError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(FetchError::new(
            FetchErrorKind::InvalidRequest,
            format!("invalid auth session name '{raw}'"),
            "Use 1-64 ASCII letters, digits, '-', '_', or '.' (no path separators)",
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validate and normalize a granted domain (lowercase hostname, no scheme/path/wildcard).
pub fn normalize_domain(raw: &str) -> Result<String, FetchError> {
    let trimmed = raw.trim();
    let candidate = if trimmed.contains("://") {
        let parsed = Url::parse(trimmed).map_err(|e| {
            FetchError::new(
                FetchErrorKind::InvalidRequest,
                format!("invalid domain/URL '{raw}': {e}"),
                "Pass a hostname like notion.so",
            )
        })?;
        parsed.host_str().unwrap_or_default().to_owned()
    } else {
        trimmed.to_owned()
    };
    let clean = candidate.trim_end_matches('.').to_ascii_lowercase();
    if clean.is_empty()
        || clean.len() > 253
        || clean.contains(['/', '?', '#', '@', ':', '*', ' '])
        || !clean.contains('.')
        || clean.starts_with('.')
        || clean.contains("..")
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return Err(FetchError::new(
            FetchErrorKind::InvalidRequest,
            format!("invalid auth domain '{raw}'"),
            "Provide an explicit domain name such as notion.so (no wildcards or credentials)",
        ));
    }
    Ok(clean)
}

/// Whether `host` equals `domain` or is a strict subdomain of `domain`.
pub fn host_matches_domain(host: &str, domain: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    let d = domain.trim_end_matches('.').to_ascii_lowercase();
    h == d
        || h.strip_suffix(&d)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

pub fn default_auth_root() -> Result<PathBuf, FetchError> {
    if let Ok(explicit) = std::env::var(AUTH_DIR_ENV) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("rustscrapling").join("auth"));
        }
    }
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let trimmed = local.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("rustscrapling").join("auth"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed)
                .join(".local")
                .join("share")
                .join("rustscrapling")
                .join("auth"));
        }
    }
    Err(auth_store_error(
        "could not determine per-user auth directory (HOME / XDG_DATA_HOME unset); refusing /tmp",
    ))
}

fn reject_symlink(path: &Path) -> Result<(), FetchError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(auth_store_error(format!(
            "refusing symlink auth path {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(auth_store_error(format!(
            "inspecting {}: {e}",
            path.display()
        ))),
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), FetchError> {
    reject_symlink(path)?;
    std::fs::create_dir_all(path)
        .map_err(|e| auth_store_error(format!("creating directory {}: {e}", path.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| auth_store_error(format!("setting 0700 on {}: {e}", path.display())))?;
    }
    Ok(())
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn auth_required_error(
    domain: &str,
    session: &str,
    provider: Option<&str>,
    message: impl Into<String>,
) -> FetchError {
    let via = provider.map(|p| format!(" --via {p}")).unwrap_or_default();
    let sess = if session == DEFAULT_AUTH_SESSION {
        String::new()
    } else {
        format!(" --session {session}")
    };
    FetchError::new(
        FetchErrorKind::AuthRequired,
        message,
        format!("Run: rustscrapling auth add {domain}{via}{sess}"),
    )
}

pub fn auth_consent_required_error(
    _domain: &str,
    message: impl Into<String>,
    hint: impl Into<String>,
) -> FetchError {
    FetchError::new(FetchErrorKind::AuthConsentRequired, message, hint)
}

pub fn auth_scope_error(domain: &str, detail: &str) -> FetchError {
    FetchError::new(
        FetchErrorKind::AuthScope,
        detail.to_owned(),
        format!(
            "Auth session is restricted to '{domain}' and its configured SSO provider; add additional domains explicitly with `rustscrapling auth add <domain>`"
        ),
    )
}

pub fn auth_busy_error(session: &str) -> FetchError {
    FetchError::new(
        FetchErrorKind::AuthBusy,
        format!("auth session profile '{session}' is currently locked by another process"),
        "Close the active browser/daemon session using this auth profile and retry",
    )
}

pub fn auth_store_error(detail: impl Into<String>) -> FetchError {
    FetchError::new(
        FetchErrorKind::AuthStore,
        detail,
        "Check auth profile permissions (0700), grants.json (0600), and OS keyring availability",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-auth-test-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn grants_roundtrip_subdomain_match_and_permissions() {
        let root = scratch("grants");
        let store = AuthStore::open(&root);
        let profile = store.ensure_profile_dir("default").unwrap();
        assert!(profile.is_dir());

        let g = store
            .grant_domain(
                "Notion.SO",
                "default",
                Some(AuthProvider::Google),
                Some("alice@example.com"),
            )
            .unwrap();
        assert_eq!(g.domain, "notion.so");
        assert_eq!(g.provider.as_deref(), Some("google"));

        assert!(store
            .grant_for_url("https://www.notion.so/page-123")
            .unwrap()
            .is_some());
        assert!(store
            .grant_for_url("https://evil-notion.so/phish")
            .unwrap()
            .is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p_mode = std::fs::metadata(&profile).unwrap().permissions().mode() & 0o777;
            let g_mode = std::fs::metadata(store.grants_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(p_mode, 0o700);
            assert_eq!(g_mode, 0o600);
        }

        assert!(store
            .record_success("notion.so", Some(1_900_000_000))
            .unwrap());
        let loaded = store.get_grant("notion.so").unwrap().unwrap();
        assert!(loaded.last_success_at_unix_s.is_some());
        assert_eq!(loaded.earliest_cookie_expiry_unix_s, Some(1_900_000_000));

        let (removed_dir, revoked) = store.logout_session("default").unwrap();
        assert!(removed_dir);
        assert_eq!(revoked, 1);
        assert!(store.list_grants().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn security_policies_enforce_scope_methods_accounts_and_cookie_isolation() {
        let grant = AuthGrant {
            domain: "notion.so".into(),
            session: "default".into(),
            provider: Some("google".into()),
            account: None,
            granted_at_unix_s: 1,
            last_success_at_unix_s: None,
            earliest_cookie_expiry_unix_s: None,
        };

        // Read-only methods only.
        assert!(enforce_read_only_method("GET").is_ok());
        assert!(enforce_read_only_method("head").is_ok());
        assert_eq!(
            enforce_read_only_method("POST").unwrap_err().kind,
            FetchErrorKind::AuthScope
        );

        // Navigation scope allows granted domain & configured provider only.
        assert!(check_navigation_scope(&grant, "https://www.notion.so/doc").is_ok());
        assert!(check_navigation_scope(&grant, "https://accounts.google.com/o/oauth2").is_ok());
        assert_eq!(
            check_navigation_scope(&grant, "https://untrusted.example/steal")
                .unwrap_err()
                .kind,
            FetchErrorKind::AuthScope
        );

        // Multiple accounts refuse auto-pick (D-063).
        let accounts = vec!["a@example.com".into(), "b@example.com".into()];
        assert_eq!(
            select_account(&accounts, None).unwrap_err().kind,
            FetchErrorKind::AuthConsentRequired
        );
        assert_eq!(
            select_account(&accounts, Some("B@example.com")).unwrap(),
            "b@example.com"
        );
        assert_eq!(
            select_account(&accounts[..1], None).unwrap(),
            "a@example.com"
        );

        // Provider cookies are excluded and cookie values never leak in Debug or metadata.
        let secret = "SUPER_SECRET_COOKIE_VALUE_99999";
        let cookies = vec![
            AuthCookie {
                domain: ".notion.so".into(),
                name: "token_v2".into(),
                value: secret.into(),
                path: "/".into(),
                secure: true,
                expires_unix_s: Some(2_000_000_000),
            },
            AuthCookie {
                domain: ".accounts.google.com".into(),
                name: "SID".into(),
                value: "GOOGLE_ROOT_SID".into(),
                path: "/".into(),
                secure: true,
                expires_unix_s: Some(1_800_000_000),
            },
            AuthCookie {
                domain: "other.example".into(),
                name: "other".into(),
                value: "OTHER".into(),
                path: "/".into(),
                secure: true,
                expires_unix_s: None,
            },
        ];
        let filtered = filter_cookies_for_grant(&grant, &cookies);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "token_v2");
        assert_eq!(earliest_cookie_expiry(&filtered), Some(2_000_000_000));
        let dbg = format!("{:?}", filtered[0]);
        assert!(!dbg.contains(secret));
        let meta = AuthMetadata {
            session: grant.session.clone(),
            domain: grant.domain.clone(),
            cookies_sent: filtered.len(),
            refreshed: false,
        };
        let meta_json = serde_json::to_string(&meta).unwrap();
        assert!(!meta_json.contains(secret));
    }

    #[test]
    fn manual_login_args_omit_cdp_and_refuse_basic_without_opt_in() {
        let dir = PathBuf::from("/home/user/.local/share/rustscrapling/auth/default/chrome");
        let args =
            build_manual_login_args(&dir, "https://accounts.google.com/", Some("detect"), false)
                .unwrap();
        for a in &args {
            assert!(!a.contains("remote-debugging"), "forbidden arg: {a}");
            assert!(!a.contains("headless"), "forbidden arg: {a}");
            assert!(!a.contains("enable-automation"), "forbidden arg: {a}");
        }
        assert_eq!(
            build_manual_login_args(&dir, "https://accounts.google.com/", Some("basic"), false)
                .unwrap_err()
                .kind,
            FetchErrorKind::AuthStore
        );
        assert!(
            build_manual_login_args(&dir, "https://accounts.google.com/", Some("basic"), true)
                .is_ok()
        );
    }

    #[test]
    fn profile_lock_reports_auth_busy_and_login_wall_reports_auth_required() {
        let root = scratch("lock");
        let store = AuthStore::open(&root);
        let _guard = store.try_lock_profile("work").unwrap();
        assert_eq!(
            store.try_lock_profile("work").unwrap_err().kind,
            FetchErrorKind::AuthBusy
        );
        drop(_guard);
        assert!(store.try_lock_profile("work").is_ok());

        let grant = AuthGrant {
            domain: "notion.so".into(),
            session: "work".into(),
            provider: Some("google".into()),
            account: None,
            granted_at_unix_s: 1,
            last_success_at_unix_s: None,
            earliest_cookie_expiry_unix_s: None,
        };
        let err = check_authenticated_response(
            &grant,
            200,
            "https://www.notion.so/login",
            "<html><body><form><input type='password'></form></body></html>",
            20,
            Some("nav .sidebar"),
        )
        .unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::AuthRequired);
        assert!(err
            .hint
            .contains("rustscrapling auth add notion.so --via google --session work"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
