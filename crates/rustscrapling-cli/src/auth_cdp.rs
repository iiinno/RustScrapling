//! Real Chrome for Testing CDP [`AuthBrowserProvider`] adapter
//! (Issue #122 M1/M2 §3.1–§3.5, D-063).
//!
//! Security invariants:
//! - Launches **Chrome for Testing ONLY** (never Obscura and never the user's
//!   daily Chrome profile).
//! - Uses the persistent dedicated profile at `<auth_root>/<session>/chrome/`
//!   (`0700`) with `owned_profile: None` so shutdown/drop never deletes it.
//! - Defaults to the OS keyring for cookie encryption; refuses
//!   `--password-store=basic` unless `RUSTSCRAPLING_AUTH_ALLOW_PLAIN_STORE=1`
//!   (opt-in, default `false`).
//! - Never auto-clicks OAuth consent screens or interactive challenges
//!   (2FA/OTP/CAPTCHA/re-auth); never auto-picks among multiple accounts
//!   without an explicit `--account` grant field (D-063).
//! - Never exports identity-provider cookies (`accounts.google.com`, etc.)
//!   outside the auth browser and never logs cookie values.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustscrapling_browser::{
    auth_chrome_launch_args, BrowserClient, BrowserError, BrowserGetOptions, BrowserPage,
    CdpCookie, LaunchOptions, NetGuard, CHROME_SANDBOX_HINT,
};
use rustscrapling_fetch::auth::{
    auth_busy_error, auth_store_error, check_navigation_scope, AuthCookie, AuthGrant, AuthProvider,
    AuthStore, PlaybookAuthSpec,
};
use rustscrapling_fetch::auth_runtime::{
    AuthBrowserProvider, AuthCookiesFuture, AuthFetchFuture, AuthRuntime, AuthSsoFuture,
    SsoAttemptOutcome,
};
use rustscrapling_fetch::auth_sso::{
    classify_provider_page, extract_sso_action_url, sso_button_candidates, sso_outcome_for_page,
};
use rustscrapling_fetch::{FetchError, FetchErrorKind, FetchResponse, FetchTier};
use tokio::sync::Mutex as AsyncMutex;

/// Opt-in environment variable allowing `--password-store=basic` for headless
/// CDP auth profile launches on servers without an OS keyring (D-063).
pub const AUTH_ALLOW_PLAIN_STORE_ENV: &str = "RUSTSCRAPLING_AUTH_ALLOW_PLAIN_STORE";

/// Optional `--password-store` backend override matching `auth login --password-store`.
pub const AUTH_PASSWORD_STORE_ENV: &str = "RUSTSCRAPLING_AUTH_PASSWORD_STORE";

const DEFAULT_AUTH_NAV_TIMEOUT: Duration = Duration::from_secs(15);
const SSO_CLICK_SETTLE_MAX: Duration = Duration::from_secs(8);
const SSO_CLICK_SETTLE_POLL: Duration = Duration::from_millis(100);
const SSO_POST_REDIRECT_SETTLE: Duration = Duration::from_millis(350);

const ALLOWED_PASSWORD_STORES: &[&str] = &[
    "basic",
    "detect",
    "gnome-libsecret",
    "kwallet",
    "kwallet5",
    "kwallet6",
];

/// Read `RUSTSCRAPLING_AUTH_ALLOW_PLAIN_STORE` (disabled by default; D-063).
pub fn allow_plain_store_from_env() -> bool {
    std::env::var(AUTH_ALLOW_PLAIN_STORE_ENV)
        .ok()
        .is_some_and(|raw| {
            let trimmed = raw.trim();
            trimmed == "1"
                || trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("yes")
        })
}

/// Read optional `RUSTSCRAPLING_AUTH_PASSWORD_STORE`.
pub fn password_store_from_env() -> Option<String> {
    std::env::var(AUTH_PASSWORD_STORE_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Build an [`AuthRuntime`] for direct CLI fetches ONLY when `target` matches
/// an explicit domain grant in the default [`AuthStore`]. Returns `None` with
/// zero Chrome startup overhead when no grant exists.
pub fn runtime_for_url(
    target: &str,
    chrome_path: Option<PathBuf>,
    chrome_no_sandbox: bool,
    navigation_timeout: Duration,
) -> Option<Arc<AuthRuntime>> {
    let store = AuthStore::open_default().ok()?;
    let _grant = store.grant_for_url(target).ok()??;
    let provider = CdpAuthBrowserProvider::new(
        store.root().to_path_buf(),
        chrome_path,
        password_store_from_env(),
        allow_plain_store_from_env(),
        chrome_no_sandbox,
        navigation_timeout
            .min(DEFAULT_AUTH_NAV_TIMEOUT)
            .max(Duration::from_secs(1)),
    );
    Some(Arc::new(AuthRuntime::new(store, Arc::new(provider))))
}

/// Build an [`AuthRuntime`] for the daemon (callers MUST gate on
/// [`rustscrapling_fetch::auth::daemon_auth_enabled()`] per D-063).
pub fn runtime_for_daemon(chrome_no_sandbox: bool) -> Option<Arc<AuthRuntime>> {
    let store = AuthStore::open_default().ok()?;
    let provider = CdpAuthBrowserProvider::new(
        store.root().to_path_buf(),
        None,
        password_store_from_env(),
        allow_plain_store_from_env(),
        chrome_no_sandbox,
        DEFAULT_AUTH_NAV_TIMEOUT,
    );
    Some(Arc::new(AuthRuntime::new(store, Arc::new(provider))))
}

/// Chrome for Testing CDP implementation of [`AuthBrowserProvider`].
///
/// Serializes in-process launches per auth session so a single profile is never
/// opened twice concurrently by the same process, without double-locking
/// `profile.lock` while [`AuthRuntime`] holds it.
pub struct CdpAuthBrowserProvider {
    auth_root: PathBuf,
    chrome_path: Option<PathBuf>,
    password_store: Option<String>,
    allow_plain_store: bool,
    chrome_no_sandbox: bool,
    navigation_timeout: Duration,
    public_only: bool,
    session_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl std::fmt::Debug for CdpAuthBrowserProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpAuthBrowserProvider")
            .field("auth_root", &self.auth_root)
            .field("chrome_path", &self.chrome_path)
            .field("password_store", &self.password_store)
            .field("allow_plain_store", &self.allow_plain_store)
            .field("chrome_no_sandbox", &self.chrome_no_sandbox)
            .field("navigation_timeout", &self.navigation_timeout)
            .field("public_only", &self.public_only)
            .finish_non_exhaustive()
    }
}

impl CdpAuthBrowserProvider {
    pub fn new(
        auth_root: PathBuf,
        chrome_path: Option<PathBuf>,
        password_store: Option<String>,
        allow_plain_store: bool,
        chrome_no_sandbox: bool,
        navigation_timeout: Duration,
    ) -> Self {
        Self {
            auth_root,
            chrome_path,
            password_store,
            allow_plain_store,
            chrome_no_sandbox,
            navigation_timeout,
            public_only: crate::policy::public_only(),
            session_locks: Mutex::new(HashMap::new()),
        }
    }

    fn session_mutex(&self, session: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self
            .session_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = map.get(session) {
            return Arc::clone(existing);
        }
        let created = Arc::new(AsyncMutex::new(()));
        map.insert(session.to_owned(), Arc::clone(&created));
        created
    }

    /// Resolve Chrome for Testing executable path (**never** Obscura; D-063).
    fn resolve_chrome_binary(&self) -> Result<PathBuf, FetchError> {
        let path = crate::auth::resolve_cft_binary(self.chrome_path.clone()).map_err(|msg| {
            FetchError::new(
                FetchErrorKind::BrowserUnavailable,
                msg,
                "Install Chrome for Testing (`rustscrapling install chrome`) or set --chrome-path / RUSTSCRAPLING_CHROME_PATH",
            )
        })?;
        if !path.is_file() {
            return Err(FetchError::new(
                FetchErrorKind::BrowserUnavailable,
                format!("Chrome for Testing executable not found: {}", path.display()),
                "Install Chrome for Testing (`rustscrapling install chrome`) or set --chrome-path / RUSTSCRAPLING_CHROME_PATH",
            ));
        }
        Ok(path)
    }

    /// Validate `password_store` policy (D-063 / Issue #122 §3.1): defaults to OS
    /// keyring and strictly refuses `basic` without explicit opt-in.
    fn validated_password_store(&self) -> Result<Option<String>, FetchError> {
        let Some(raw) = self
            .password_store
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        if raw.eq_ignore_ascii_case("basic") && !self.allow_plain_store {
            return Err(auth_store_error(format!(
                "refusing --password-store=basic without explicit {AUTH_ALLOW_PLAIN_STORE_ENV}=1 (OS keyring is required for auth profiles)"
            )));
        }
        let Some(&canonical) = ALLOWED_PASSWORD_STORES
            .iter()
            .find(|&&allowed| raw.eq_ignore_ascii_case(allowed))
        else {
            return Err(FetchError::new(
                FetchErrorKind::InvalidRequest,
                format!("unsupported auth password store '{raw}'"),
                format!(
                    "Expected detect, gnome-libsecret, kwallet, kwallet5, kwallet6, or basic (with {AUTH_ALLOW_PLAIN_STORE_ENV}=1)"
                ),
            ));
        };
        Ok(Some(canonical.to_owned()))
    }

    /// Build [`LaunchOptions`] bound to the session's persistent `0700` profile.
    pub(crate) fn build_launch_options(&self, session: &str) -> Result<LaunchOptions, FetchError> {
        let password_store = self.validated_password_store()?;
        let binary = self.resolve_chrome_binary()?;
        let profile_dir = AuthStore::open(&self.auth_root).ensure_profile_dir(session)?;

        let mut opts = LaunchOptions::new(binary);
        opts.headless = true;
        opts.user_data_dir = Some(profile_dir);
        opts.allow_plain_store = self.allow_plain_store;
        opts.no_sandbox = self.chrome_no_sandbox;
        opts.extra_args =
            auth_chrome_launch_args(password_store.as_deref(), self.allow_plain_store);
        if self.public_only {
            opts.net_guard = Some(NetGuard::new(Arc::new(
                rustscrapling_http::is_internal_address,
            )));
        }
        Ok(opts)
    }

    async fn launch_for_session(&self, session: &str) -> Result<BrowserClient, FetchError> {
        let opts = self.build_launch_options(session)?;
        BrowserClient::launch(opts)
            .await
            .map_err(|err| map_browser_error(err, session, true))
    }

    async fn get_cookies_inner(
        &self,
        session: &str,
        domain: &str,
    ) -> Result<Vec<AuthCookie>, FetchError> {
        let mutex = self.session_mutex(session);
        let _guard = mutex.lock().await;
        let client = self.launch_for_session(session).await?;
        let raw_result = client.get_cookies().await;
        let _ = client.shutdown().await;
        let raw = raw_result.map_err(|err| map_browser_error(err, session, true))?;
        Ok(convert_and_scope_cookies(raw, domain))
    }

    async fn fetch_authenticated_inner(
        &self,
        session: &str,
        url: &str,
        grant: &AuthGrant,
    ) -> Result<FetchResponse, FetchError> {
        check_navigation_scope(grant, url)?;
        let mutex = self.session_mutex(session);
        let _guard = mutex.lock().await;
        let client = self.launch_for_session(session).await?;
        let get_opts = BrowserGetOptions {
            navigation_timeout: self.navigation_timeout,
            capture_network: true,
            capture_network_bodies: false,
            ..BrowserGetOptions::default()
        };
        let nav_result = client.get(url, get_opts).await;
        let _ = client.shutdown().await;

        let resp = nav_result.map_err(|err| map_browser_error(err, session, false))?;
        check_navigation_scope(grant, &resp.final_url)?;

        let status = resp.status.unwrap_or(200);
        let headers: Vec<(String, String)> = resp.headers.into_iter().collect();
        Ok(FetchResponse::new(
            status,
            resp.final_url,
            headers,
            resp.body.into_bytes(),
            FetchTier::Browser,
        )
        .with_protocol("CDP"))
    }

    async fn attempt_headless_sso_inner(
        &self,
        grant: &AuthGrant,
        playbook_auth: Option<&PlaybookAuthSpec>,
    ) -> Result<SsoAttemptOutcome, FetchError> {
        let Some(provider) = grant.provider.as_deref().and_then(AuthProvider::parse) else {
            return Ok(SsoAttemptOutcome::Expired {
                reason: "no supported SSO provider configured for grant".to_owned(),
            });
        };
        let start_url = playbook_auth
            .and_then(|p| p.login_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://{}/", grant.domain));
        check_navigation_scope(grant, &start_url)?;

        let mutex = self.session_mutex(&grant.session);
        let _guard = mutex.lock().await;
        let client = self.launch_for_session(&grant.session).await?;
        let outcome = self
            .run_sso_on_client(&client, grant, provider, &start_url, playbook_auth)
            .await;
        let _ = client.shutdown().await;
        outcome
    }

    async fn run_sso_on_client(
        &self,
        client: &BrowserClient,
        grant: &AuthGrant,
        provider: AuthProvider,
        start_url: &str,
        playbook_auth: Option<&PlaybookAuthSpec>,
    ) -> Result<SsoAttemptOutcome, FetchError> {
        let page = client
            .open_page(false)
            .await
            .map_err(|err| map_browser_error(err, &grant.session, false))?;

        page.navigate(start_url, self.navigation_timeout)
            .await
            .map_err(|err| map_browser_error(err, &grant.session, false))?;

        let mut cur_url = page
            .current_url()
            .await
            .map_err(|err| map_browser_error(err, &grant.session, false))?;
        check_navigation_scope(grant, &cur_url)?;
        let mut cur_html = page
            .source()
            .await
            .map_err(|err| map_browser_error(err, &grant.session, false))?;

        // If the login URL stayed on the relying party, trigger the SSO button.
        if url_matches_domain(&cur_url, &grant.domain) {
            if let Some(action_url) =
                extract_sso_action_url(&cur_html, &cur_url, provider, playbook_auth)
            {
                check_navigation_scope(grant, &action_url)?;
                page.navigate(&action_url, self.navigation_timeout)
                    .await
                    .map_err(|err| map_browser_error(err, &grant.session, false))?;
            } else {
                let mut clicked = false;
                for candidate in sso_button_candidates(provider, playbook_auth) {
                    let Some(selector) = candidate.selector.as_deref() else {
                        continue;
                    };
                    if page.click_css(selector).await.is_ok() {
                        clicked = true;
                        break;
                    }
                }
                if !clicked {
                    return Ok(SsoAttemptOutcome::Expired {
                        reason: format!(
                            "could not locate {} SSO button on {}",
                            provider.as_str(),
                            grant.domain
                        ),
                    });
                }
                wait_for_navigation_settle(
                    &page,
                    &cur_url,
                    self.navigation_timeout.min(SSO_CLICK_SETTLE_MAX),
                )
                .await;
            }
            cur_url = page
                .current_url()
                .await
                .map_err(|err| map_browser_error(err, &grant.session, false))?;
            check_navigation_scope(grant, &cur_url)?;
            cur_html = page
                .source()
                .await
                .map_err(|err| map_browser_error(err, &grant.session, false))?;
        }

        let state = classify_provider_page(&cur_url, &cur_html, grant);
        match sso_outcome_for_page(state, &cur_url, grant) {
            Ok(None) => Ok(SsoAttemptOutcome::Authenticated),
            // ConsentScreen (NEVER auto-clicked!), InteractiveChallenge,
            // multi-account chooser, or LoginForm stop immediately.
            Err(stop_outcome) => Ok(stop_outcome),
            // Single unambiguously selected account (or exact `--account` match; D-063).
            Ok(Some(chosen_account)) => {
                if !click_account_option(&page, &chosen_account).await {
                    return Ok(SsoAttemptOutcome::AccountSelectionRequired {
                        accounts: vec![chosen_account],
                    });
                }
                wait_for_navigation_settle(
                    &page,
                    &cur_url,
                    self.navigation_timeout.min(SSO_CLICK_SETTLE_MAX),
                )
                .await;
                let after_url = page
                    .current_url()
                    .await
                    .map_err(|err| map_browser_error(err, &grant.session, false))?;
                check_navigation_scope(grant, &after_url)?;
                let after_html = page
                    .source()
                    .await
                    .map_err(|err| map_browser_error(err, &grant.session, false))?;
                let after_state = classify_provider_page(&after_url, &after_html, grant);
                match sso_outcome_for_page(after_state, &after_url, grant) {
                    Ok(None) => Ok(SsoAttemptOutcome::Authenticated),
                    Err(stop_outcome) => Ok(stop_outcome),
                    Ok(Some(still_account)) => Ok(SsoAttemptOutcome::AccountSelectionRequired {
                        accounts: vec![still_account],
                    }),
                }
            }
        }
    }
}

impl AuthBrowserProvider for CdpAuthBrowserProvider {
    fn get_cookies<'a>(&'a self, session: &'a str, domain: &'a str) -> AuthCookiesFuture<'a> {
        Box::pin(async move { self.get_cookies_inner(session, domain).await })
    }

    fn fetch_authenticated<'a>(
        &'a self,
        session: &'a str,
        url: &'a str,
        grant: &'a AuthGrant,
    ) -> AuthFetchFuture<'a> {
        Box::pin(async move { self.fetch_authenticated_inner(session, url, grant).await })
    }

    fn attempt_headless_sso<'a>(
        &'a self,
        grant: &'a AuthGrant,
        playbook_auth: Option<&'a PlaybookAuthSpec>,
    ) -> AuthSsoFuture<'a> {
        Box::pin(async move { self.attempt_headless_sso_inner(grant, playbook_auth).await })
    }
}

#[inline]
fn clean_domain_slice(raw: &str) -> &str {
    raw.trim().trim_start_matches('.').trim_end_matches('.')
}

/// Zero-allocation ASCII case-insensitive equivalent of `host_matches_domain`:
/// returns `true` when `host` equals `domain` or is a strict subdomain of `domain`.
#[inline]
fn host_matches_domain_ascii(host: &str, domain: &str) -> bool {
    let h = host.trim_end_matches('.');
    let d = domain.trim_end_matches('.');
    if h.eq_ignore_ascii_case(d) {
        return true;
    }
    if h.len() <= d.len() {
        return false;
    }
    let split = h.len() - d.len();
    h.as_bytes()[split - 1] == b'.' && h[split..].eq_ignore_ascii_case(d)
}

/// Convert raw CDP cookies into [`AuthCookie`] values, dropping identity
/// provider session cookies and cookies outside `domain` before they can leave
/// the auth browser layer (defense-in-depth alongside `filter_cookies_for_grant`).
pub(crate) fn convert_and_scope_cookies(raw: Vec<CdpCookie>, domain: &str) -> Vec<AuthCookie> {
    let target_domain = clean_domain_slice(domain);
    let provider_domains = AuthProvider::all_provider_domains();
    let mut out = Vec::new();
    for cookie in raw {
        let clean_dom = clean_domain_slice(&cookie.domain);
        if clean_dom.is_empty() {
            continue;
        }
        if !target_domain.is_empty()
            && !host_matches_domain_ascii(target_domain, clean_dom)
            && !host_matches_domain_ascii(clean_dom, target_domain)
        {
            continue;
        }
        // Never export provider cookies outside the auth browser (#122 §3.3–§3.4).
        if provider_domains
            .iter()
            .any(|p| host_matches_domain_ascii(clean_dom, p))
        {
            continue;
        }
        out.push(cdp_cookie_to_auth_cookie(cookie));
    }
    out
}

pub(crate) fn cdp_cookie_to_auth_cookie(cookie: CdpCookie) -> AuthCookie {
    let expires_unix_s = cookie
        .expires
        .filter(|e| e.is_finite() && *e > 0.0)
        .map(|e| e.floor() as u64);
    let path = if cookie.path.is_empty() {
        "/".to_owned()
    } else {
        cookie.path
    };
    AuthCookie {
        domain: cookie.domain,
        name: cookie.name,
        value: cookie.value,
        path,
        secure: cookie.secure,
        expires_unix_s,
    }
}

fn map_browser_error(err: BrowserError, session: &str, is_store_op: bool) -> FetchError {
    let detail = err.to_string();
    if crate::vault::contains_ascii_case_insensitive(&detail, "singletonlock")
        || crate::vault::contains_ascii_case_insensitive(&detail, "processsingleton")
        || crate::vault::contains_ascii_case_insensitive(&detail, "profile appears to be in use")
        || crate::vault::contains_ascii_case_insensitive(&detail, "already in use")
    {
        return auth_busy_error(session);
    }
    match err {
        BrowserError::Timeout(msg) => FetchError::new(
            FetchErrorKind::Timeout,
            format!("auth Chrome timed out: {msg}"),
            "Increase --timeout or retry the authenticated fetch",
        ),
        BrowserError::SandboxUnavailable(msg) => FetchError::new(
            FetchErrorKind::BrowserSandboxUnavailable,
            msg,
            CHROME_SANDBOX_HINT,
        ),
        BrowserError::InvalidArgument(msg) if msg.contains("executable not found") => {
            FetchError::new(
                FetchErrorKind::BrowserUnavailable,
                msg,
                "Install Chrome for Testing (`rustscrapling install chrome`) or pass --chrome-path",
            )
        }
        other if is_store_op => {
            auth_store_error(format!("auth Chrome profile CDP failure: {other}"))
        }
        other => FetchError::new(
            FetchErrorKind::RenderFailed,
            format!("auth Chrome navigation failed: {other}"),
            "Verify the auth profile with `rustscrapling auth status` or re-run `rustscrapling auth login`",
        ),
    }
}

fn url_matches_domain(url: &str, domain: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|host| host_matches_domain_ascii(host, domain))
        })
        .unwrap_or(false)
}

async fn wait_for_navigation_settle(page: &BrowserPage, previous_url: &str, timeout: Duration) {
    let started = std::time::Instant::now();
    while started.elapsed() < timeout {
        tokio::time::sleep(SSO_CLICK_SETTLE_POLL).await;
        if let Ok(now_url) = page.current_url().await {
            if now_url != previous_url {
                tokio::time::sleep(SSO_POST_REDIRECT_SETTLE).await;
                return;
            }
        }
    }
}

fn css_attr_escape(value: &str) -> Option<String> {
    if value.is_empty() || value.len() > 254 || value.chars().any(char::is_control) {
        return None;
    }
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    Some(out)
}

async fn click_account_option(page: &BrowserPage, account: &str) -> bool {
    let Some(escaped) = css_attr_escape(account) else {
        return false;
    };
    for attr in [
        "data-identifier",
        "data-email",
        "data-account-email",
        "data-account",
    ] {
        let selector = format!("[{attr}=\"{escaped}\"]");
        if page.click_css(&selector).await.is_ok() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustscrapling_browser::chrome_launch_args;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-auth-cdp-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rejects_basic_password_store_without_opt_in_and_invalid_store_names() {
        let dir = scratch("pw-store");
        let fake_chrome = dir.join("chrome");
        std::fs::write(&fake_chrome, b"stub").unwrap();

        let refused = CdpAuthBrowserProvider::new(
            dir.join("auth"),
            Some(fake_chrome.clone()),
            Some("basic".to_owned()),
            false,
            false,
            DEFAULT_AUTH_NAV_TIMEOUT,
        );
        let err = refused.build_launch_options("default").unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::AuthStore);
        assert!(err.message.contains("basic"));

        let unsupported = CdpAuthBrowserProvider::new(
            dir.join("auth"),
            Some(fake_chrome.clone()),
            Some("plaintext-invalid".to_owned()),
            true,
            false,
            DEFAULT_AUTH_NAV_TIMEOUT,
        );
        let err = unsupported.build_launch_options("default").unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::InvalidRequest);

        // Default (OS keyring) omits `--password-store=basic` and preserves persistent dir.
        let keyring = CdpAuthBrowserProvider::new(
            dir.join("auth"),
            Some(fake_chrome.clone()),
            None,
            false,
            false,
            DEFAULT_AUTH_NAV_TIMEOUT,
        );
        let opts = keyring.build_launch_options("default").unwrap();
        let expected_profile = dir.join("auth").join("default").join("chrome");
        assert_eq!(
            opts.user_data_dir.as_deref(),
            Some(expected_profile.as_path())
        );
        let args = chrome_launch_args(&opts, expected_profile.as_path());
        assert!(!args.iter().any(|a| a == "--password-store=basic"));
        assert!(!args.iter().any(|a| a == "--use-mock-keychain"));
        assert!(!args.iter().any(|a| a == "--disable-cookie-encryption"));

        // Opt-in allows `--password-store=basic`.
        let plain = CdpAuthBrowserProvider::new(
            dir.join("auth"),
            Some(fake_chrome),
            Some("basic".to_owned()),
            true,
            false,
            DEFAULT_AUTH_NAV_TIMEOUT,
        );
        let plain_opts = plain.build_launch_options("default").unwrap();
        let plain_args = chrome_launch_args(&plain_opts, expected_profile.as_path());
        assert!(plain_args.iter().any(|a| a == "--password-store=basic"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_cft_binary_returns_typed_browser_unavailable() {
        let dir = scratch("missing-cft");
        let missing = dir.join("does-not-exist-chrome");
        let provider = CdpAuthBrowserProvider::new(
            dir.join("auth"),
            Some(missing),
            None,
            false,
            false,
            DEFAULT_AUTH_NAV_TIMEOUT,
        );
        let err = provider.build_launch_options("default").unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::BrowserUnavailable);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn convert_and_scope_cookies_drops_provider_and_unrelated_domains_and_redacts_debug() {
        let secret = "SECRET_TOKEN_123456";
        let raw = vec![
            CdpCookie {
                domain: "app.example.com".to_owned(),
                name: "session".to_owned(),
                value: secret.to_owned(),
                path: "/".to_owned(),
                secure: true,
                expires: Some(1_900_000_000.9),
            },
            CdpCookie {
                domain: ".accounts.google.com".to_owned(),
                name: "SID".to_owned(),
                value: "GOOGLE_PROVIDER_SECRET".to_owned(),
                path: "/".to_owned(),
                secure: true,
                expires: Some(1_950_000_000.0),
            },
            CdpCookie {
                domain: "evil.test".to_owned(),
                name: "other".to_owned(),
                value: "OTHER_SECRET".to_owned(),
                path: "/".to_owned(),
                secure: false,
                expires: None,
            },
        ];

        let scoped = convert_and_scope_cookies(raw, "example.com");
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].name, "session");
        assert_eq!(scoped[0].expires_unix_s, Some(1_900_000_000));
        let dbg = format!("{:?}", scoped[0]);
        assert!(!dbg.contains(secret), "secret leaked in Debug: {dbg}");
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn singleton_lock_error_maps_to_auth_busy() {
        let err = map_browser_error(
            BrowserError::Io("Failed to create ProcessSingleton / SingletonLock".into()),
            "default",
            true,
        );
        assert_eq!(err.kind, FetchErrorKind::AuthBusy);
    }

    #[test]
    #[ignore = "manual release micro-benchmark for Loop 3 Track L3-07"]
    fn bench_auth_cdp_hot_paths() {
        use std::hint::black_box;
        use std::time::Instant;

        // 1. convert_and_scope_cookies over 2,000 CDP cookies x 50 iters
        let raw_template: Vec<CdpCookie> = (0..2000)
            .map(|i| {
                let domain = match i % 10 {
                    0 => ".app.example.com".to_owned(),
                    1 => "example.com".to_owned(),
                    2 => ".accounts.google.com".to_owned(),
                    3 => ".login.microsoftonline.com".to_owned(),
                    4 => ".github.com".to_owned(),
                    _ => format!(".unrelated{}.test.invalid", i % 100),
                };
                CdpCookie {
                    domain,
                    name: format!("cookie_{i}"),
                    value: format!("val_{i:06}"),
                    path: if i % 4 == 0 {
                        String::new()
                    } else {
                        "/app".to_owned()
                    },
                    secure: i % 2 == 0,
                    expires: if i % 3 == 0 {
                        Some(1_900_000_000.5)
                    } else {
                        None
                    },
                }
            })
            .collect();

        let t0 = Instant::now();
        let mut scoped_total = 0usize;
        for _ in 0..50 {
            let scoped = convert_and_scope_cookies(raw_template.clone(), black_box("example.com"));
            scoped_total += scoped.len();
        }
        let scope_us = t0.elapsed().as_micros();

        // 2. url_matches_domain over 2,000 URLs x 20 iters
        let urls: Vec<String> = (0..2000)
            .map(|i| match i % 3 {
                0 => format!("https://sub{}.example.com/page/{i}", i % 20),
                1 => format!("https://accounts.google.com/o/oauth2/{i}"),
                _ => format!("https://other{}.invalid/path/{i}", i % 50),
            })
            .collect();
        let t1 = Instant::now();
        let mut url_hits = 0usize;
        for _ in 0..20 {
            for u in &urls {
                if url_matches_domain(black_box(u), black_box("example.com")) {
                    url_hits += 1;
                }
            }
        }
        let url_us = t1.elapsed().as_micros();

        println!(
            "BENCH_AUTH_CDP scope_cookies_us={scope_us} total={scoped_total} | url_matches_us={url_us} hits={url_hits}"
        );
    }
}
