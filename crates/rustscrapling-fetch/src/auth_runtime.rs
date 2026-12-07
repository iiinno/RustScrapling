//! Authenticated acquisition runtime wiring and security invariants
//! (Issue #122 M1/M2 §3.4–§3.7, D-063).
//!
//! Enforces:
//! - Strictly opt-in execution: ungranted domains bypass the auth runtime with
//!   zero provider calls and zero cookies attached.
//! - Read-only HTTP methods (`GET` / `HEAD` only; mutations fail with `AuthScope`).
//! - Top-level and HTTP redirect navigation scoping against `grant.domain` and
//!   configured SSO provider domains (`AuthScope`), preventing cookie leakage
//!   across cross-domain redirects.
//! - Sticky/direct IP HTTP transport (no proxy rotation) and dedicated auth
//!   Chrome profile (never Obscura).
//! - Per-session `low-load` rate limiter (default max 2 concurrent, 1000ms min
//!   interval).
//! - Isolated `(host, session)` tier learning distinct from anonymous `host`.
//! - In-memory cookie header construction using `filter_cookies_for_grant`
//!   (provider cookies never leave the browser), RFC 6265 path/secure/expiry
//!   rules, immediate buffer zeroization, and zero cookie values in errors,
//!   traces, `AuthMetadata`, or `grants.json`.

use crate::auth::{
    auth_consent_required_error, auth_required_error, check_authenticated_response,
    check_navigation_scope, earliest_cookie_expiry, enforce_read_only_method,
    filter_cookies_for_grant, host_matches_domain, AuthCookie, AuthGrant, AuthMetadata,
    AuthProvider, AuthStore, PlaybookAuthSpec, DEFAULT_AUTH_SESSION,
};
use crate::blocked_page;
use crate::escalate::{domain, overall_timeout_error, visible_text_len};
use crate::login_wall::is_login_url;
use crate::types::{FetchError, FetchErrorKind, FetchResponse, FetchTier, TierAttemptTrace};
use crate::{Fetcher, Learned};
use rustscrapling_http::{HttpClient, HttpRequest};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use url::Url;
use zeroize::Zeroize;

/// Default maximum concurrent authenticated fetches per session (#122 §3.7 `low-load`).
pub const DEFAULT_AUTH_MAX_CONCURRENT: usize = 2;

/// Default minimum interval between authenticated fetches in the same session (#122 §3.7).
pub const DEFAULT_AUTH_MIN_INTERVAL: Duration = Duration::from_millis(1000);

const DEFAULT_AUTH_MAX_REDIRECTS: usize = 10;

pub type AuthCookiesFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<AuthCookie>, FetchError>> + Send + 'a>>;
pub type AuthFetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send + 'a>>;
pub type AuthSsoFuture<'a> =
    Pin<Box<dyn Future<Output = Result<SsoAttemptOutcome, FetchError>> + Send + 'a>>;

/// Outcome of a single headless SSO refresh attempt (#122 §3.3, §3.5).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SsoAttemptOutcome {
    /// SSO completed without user interaction and updated site session state.
    Authenticated,
    /// Consent screen or interactive challenge (2FA/CAPTCHA/re-auth) requires
    /// manual user action. Never auto-clicked.
    ConsentRequired { reason: String, url: String },
    /// Multiple accounts are signed in and no matching `--account` was set (D-063).
    AccountSelectionRequired { accounts: Vec<String> },
    /// Provider session is expired or missing; full interactive login required.
    Expired { reason: String },
}

/// Dedicated auth browser profile backend abstraction (Chrome for Testing, never Obscura).
pub trait AuthBrowserProvider: Send + Sync {
    /// Read cookies for `domain` from the session's dedicated auth Chrome
    /// profile (modeling CDP `Storage.getCookies`).
    fn get_cookies<'a>(&'a self, session: &'a str, domain: &'a str) -> AuthCookiesFuture<'a>;

    /// Fetch `url` inside the session's dedicated auth Chrome profile (never
    /// Obscura and never the user's daily browser profile).
    fn fetch_authenticated<'a>(
        &'a self,
        session: &'a str,
        url: &'a str,
        grant: &'a AuthGrant,
    ) -> AuthFetchFuture<'a>;

    /// Attempt headless SSO re-authentication once using the session's existing
    /// identity-provider login (#122 §3.3). Implementations must **never**
    /// auto-click OAuth consent screens or auto-pick multiple accounts.
    fn attempt_headless_sso<'a>(
        &'a self,
        grant: &'a AuthGrant,
        playbook_auth: Option<&'a PlaybookAuthSpec>,
    ) -> AuthSsoFuture<'a>;
}

/// Configuration for [`AuthRuntime`] per-session `low-load` pacing (#122 §3.7).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct AuthRuntimeConfig {
    /// Maximum concurrent authenticated fetches per session (default: `2`).
    pub max_concurrent_per_session: usize,
    /// Minimum spacing between request starts within a session (default: `1000ms`).
    pub min_interval: Duration,
}

impl Default for AuthRuntimeConfig {
    fn default() -> Self {
        Self {
            max_concurrent_per_session: DEFAULT_AUTH_MAX_CONCURRENT,
            min_interval: DEFAULT_AUTH_MIN_INTERVAL,
        }
    }
}

struct SessionLimiter {
    semaphore: Arc<Semaphore>,
    last_slot: AsyncMutex<Option<tokio::time::Instant>>,
    min_interval: Duration,
}

impl SessionLimiter {
    fn new(config: AuthRuntimeConfig) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(config.max_concurrent_per_session.max(1))),
            last_slot: AsyncMutex::new(None),
            min_interval: config.min_interval,
        }
    }

    async fn acquire(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<OwnedSemaphorePermit, FetchError> {
        let permit = tokio::time::timeout_at(deadline, Arc::clone(&self.semaphore).acquire_owned())
            .await
            .map_err(|_| {
                FetchError::new(
                    FetchErrorKind::Timeout,
                    "timed out waiting for auth session concurrency slot",
                    "Increase --timeout or reduce concurrent requests on the same auth session",
                )
            })?
            .map_err(|_| {
                FetchError::new(
                    FetchErrorKind::AuthStore,
                    "auth session rate limiter semaphore closed",
                    "Retry the request",
                )
            })?;

        if !self.min_interval.is_zero() {
            let sleep_until = {
                let mut guard = self.last_slot.lock().await;
                let now = tokio::time::Instant::now();
                let next_slot = match *guard {
                    Some(prev) => {
                        let candidate = prev + self.min_interval;
                        if candidate > now {
                            candidate
                        } else {
                            now
                        }
                    }
                    None => now,
                };
                if next_slot > deadline {
                    let wait_ms = next_slot.saturating_duration_since(now).as_millis() as u64;
                    return Err(FetchError::new(
                        FetchErrorKind::RateLimited,
                        format!(
                            "auth session low-load pacing wait ({wait_ms}ms) exceeds remaining deadline"
                        ),
                        "Increase --timeout or space out authenticated requests",
                    )
                    .with_retry_after_s(Some((wait_ms / 1000).max(1))));
                }
                *guard = Some(next_slot);
                next_slot
            };
            let now = tokio::time::Instant::now();
            if sleep_until > now {
                tokio::time::sleep_until(sleep_until).await;
            }
        }

        Ok(permit)
    }
}

/// Opt-in runtime wiring connecting [`AuthStore`], an [`AuthBrowserProvider`],
/// and per-session `low-load` rate limiting to [`Fetcher`].
pub struct AuthRuntime {
    store: AuthStore,
    provider: Arc<dyn AuthBrowserProvider>,
    config: AuthRuntimeConfig,
    limiters: std::sync::Mutex<HashMap<String, Arc<SessionLimiter>>>,
}

impl std::fmt::Debug for AuthRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRuntime")
            .field("store_root", &self.store.root())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AuthRuntime {
    pub fn new(store: AuthStore, provider: Arc<dyn AuthBrowserProvider>) -> Self {
        Self::with_config(store, provider, AuthRuntimeConfig::default())
    }

    pub fn with_config(
        store: AuthStore,
        provider: Arc<dyn AuthBrowserProvider>,
        config: AuthRuntimeConfig,
    ) -> Self {
        Self {
            store,
            provider,
            config,
            limiters: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn store(&self) -> &AuthStore {
        &self.store
    }

    pub fn provider(&self) -> &Arc<dyn AuthBrowserProvider> {
        &self.provider
    }

    pub fn config(&self) -> AuthRuntimeConfig {
        self.config
    }

    async fn acquire_session_permit(
        &self,
        session: &str,
        deadline: tokio::time::Instant,
    ) -> Result<OwnedSemaphorePermit, FetchError> {
        let limiter = {
            let mut map = self
                .limiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(
                map.entry(session.to_owned())
                    .or_insert_with(|| Arc::new(SessionLimiter::new(self.config))),
            )
        };
        limiter.acquire(deadline).await
    }
}

/// Composite tier-learning key isolating authenticated `(host, session)`
/// measurements from anonymous `host` records (#122 §3.4).
pub fn auth_learning_key(host: &str, session: &str) -> String {
    format!(
        "auth:{}@{}",
        host.trim().to_ascii_lowercase(),
        session.trim()
    )
}

/// Build an in-memory `Cookie` request header for `target_url` from cookies
/// retrieved for `grant`.
///
/// Security guarantees:
/// - Applies [`filter_cookies_for_grant`] first so identity-provider cookies
///   are **never** exported outside the auth browser.
/// - Refuses to attach cookies when `target_url` is on a provider host distinct
///   from `grant.domain`.
/// - Enforces RFC 6265 host/subdomain domain matching, path-prefix boundary
///   matching, `Secure` flag (`https` only — `http` omits `secure: true`
///   cookies), and expiration (`expires_unix_s <= now_unix_s` skipped).
/// - Drops cookies containing CR/LF/NUL control characters or empty names.
/// - Returns `(header_value, cookies_sent, earliest_expiry)`. Callers must
///   **never** log or serialize `header_value`.
pub fn build_cookie_header(
    grant: &AuthGrant,
    target_url: &str,
    cookies: &[AuthCookie],
    now_unix_s: u64,
) -> Result<(Option<String>, usize, Option<u64>), FetchError> {
    let parsed = Url::parse(target_url).map_err(|e| {
        FetchError::new(
            FetchErrorKind::InvalidRequest,
            format!("invalid URL '{target_url}': {e}"),
            "Provide a valid http:// or https:// URL",
        )
    })?;
    let Some(host) = parsed.host_str() else {
        return Ok((None, 0, None));
    };
    let target_host = host.trim_end_matches('.').to_ascii_lowercase();

    // Never send site cookies to an external identity-provider host.
    if !host_matches_domain(&target_host, &grant.domain) {
        return Ok((None, 0, None));
    }

    let is_https = parsed.scheme().eq_ignore_ascii_case("https");
    let req_path = parsed.path();

    let grant_scoped = filter_cookies_for_grant(grant, cookies);
    let mut matched: Vec<&AuthCookie> = grant_scoped
        .into_iter()
        .filter(|cookie| {
            if cookie.name.is_empty()
                || has_header_ctl(&cookie.name)
                || has_header_ctl(&cookie.value)
            {
                return false;
            }
            if cookie.expires_unix_s.is_some_and(|exp| exp <= now_unix_s) {
                return false;
            }
            if cookie.secure && !is_https {
                return false;
            }
            let raw_dom = cookie.domain.trim();
            let clean_dom = raw_dom
                .trim_start_matches('.')
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if clean_dom.is_empty() {
                return false;
            }
            let domain_ok = if raw_dom.starts_with('.') {
                host_matches_domain(&target_host, &clean_dom)
            } else {
                target_host == clean_dom
            };
            domain_ok && cookie_path_matches(req_path, &cookie.path)
        })
        .collect();

    if matched.is_empty() {
        return Ok((None, 0, None));
    }

    // RFC 6265 §5.4: longer cookie paths appear earlier.
    matched.sort_by_key(|a| std::cmp::Reverse(a.path.len()));

    let earliest = earliest_cookie_expiry(&matched);
    let count = matched.len();
    let mut header = String::new();
    for (idx, c) in matched.iter().enumerate() {
        if idx > 0 {
            header.push_str("; ");
        }
        header.push_str(&c.name);
        header.push('=');
        header.push_str(&c.value);
    }
    Ok((Some(header), count, earliest))
}

fn cookie_path_matches(req_path: &str, cookie_path: &str) -> bool {
    let cpath = if cookie_path.is_empty() {
        "/"
    } else {
        cookie_path
    };
    if cpath == "/" {
        return req_path.starts_with('/') || req_path.is_empty();
    }
    if req_path == cpath {
        return true;
    }
    if let Some(rest) = req_path.strip_prefix(cpath) {
        cpath.ends_with('/') || rest.starts_with('/')
    } else {
        false
    }
}

fn has_header_ctl(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_provider_host(grant: &AuthGrant, url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let clean_host = host.trim_end_matches('.').to_ascii_lowercase();
    if host_matches_domain(&clean_host, &grant.domain) {
        return false;
    }
    if AuthProvider::all_provider_domains()
        .iter()
        .any(|p| host_matches_domain(&clean_host, p))
    {
        return true;
    }
    grant
        .provider
        .as_deref()
        .and_then(AuthProvider::parse)
        .is_some_and(|p| {
            p.domains()
                .iter()
                .any(|pdom| host_matches_domain(&clean_host, pdom))
        })
}

fn evaluate_auth_response(
    grant: &AuthGrant,
    method: &str,
    resp: &FetchResponse,
    logged_in_selector: Option<&str>,
) -> Result<(), FetchError> {
    if is_provider_host(grant, &resp.final_url) {
        return Err(auth_required_error(
            &grant.domain,
            &grant.session,
            grant.provider.as_deref(),
            format!(
                "{} redirected to SSO provider and needs a fresh login",
                grant.domain
            ),
        ));
    }
    if method.eq_ignore_ascii_case("HEAD") && (200..300).contains(&resp.status) {
        if is_login_url(&resp.final_url) {
            return Err(auth_required_error(
                &grant.domain,
                &grant.session,
                grant.provider.as_deref(),
                format!("{} redirected HEAD request to login URL", grant.domain),
            ));
        }
        return Ok(());
    }
    let (html, _) = resp.text();
    let extracted_chars = visible_text_len(&resp.body).unwrap_or(0);
    check_authenticated_response(
        grant,
        resp.status,
        &resp.final_url,
        &html,
        extracted_chars,
        logged_in_selector,
    )
}

fn redact_cookie_values_in_error(err: &mut FetchError, cookies: &[AuthCookie]) {
    for cookie in cookies {
        if cookie.value.len() >= 6 {
            if err.message.contains(&cookie.value) {
                err.message = err.message.replace(&cookie.value, "<redacted>");
            }
            if err.hint.contains(&cookie.value) {
                err.hint = err.hint.replace(&cookie.value, "<redacted>");
            }
            if let Some(ref mut final_url) = err.final_url {
                if final_url.contains(&cookie.value) {
                    *final_url = final_url.replace(&cookie.value, "<redacted>");
                }
            }
        }
    }
}

fn add_command_hint(grant: &AuthGrant) -> String {
    let via = grant
        .provider
        .as_deref()
        .map(|p| format!(" --via {p}"))
        .unwrap_or_default();
    let sess = if grant.session == DEFAULT_AUTH_SESSION {
        String::new()
    } else {
        format!(" --session {}", grant.session)
    };
    format!("rustscrapling auth add {}{via}{sess}", grant.domain)
}

fn header_value_ci<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

impl Fetcher {
    /// Return the learned best tier for `(host, session)`, completely isolated
    /// from anonymous `host` tier learning (#122 §3.4).
    pub async fn learned_auth_tier(&self, url: &str, session: &str) -> Option<FetchTier> {
        let host = domain(url).ok()?;
        let key = auth_learning_key(&host, session);
        let mut map = self.learned.lock().await;
        match map.get(&key) {
            Some(entry) if entry.expires > Instant::now() => entry.best_tier(),
            Some(_) => {
                map.remove(&key);
                None
            }
            None => None,
        }
    }

    pub(crate) async fn record_auth_outcome(
        &self,
        url: &str,
        session: &str,
        tier: FetchTier,
        success: bool,
        elapsed_ms: u64,
    ) {
        if let Ok(host) = domain(url) {
            let key = auth_learning_key(&host, session);
            let now = Instant::now();
            let now_ms = crate::learning::now_unix_ms();
            let updated_stats = {
                let mut map = self.learned.lock().await;
                let entry = map.entry(key.clone()).or_insert_with(|| Learned {
                    tiers: BTreeMap::new(),
                    warmup: None,
                    expires: now + self.options.learning_ttl,
                });
                if entry.expires <= now {
                    entry.tiers.clear();
                    entry.warmup = None;
                }
                entry.expires = now + self.options.learning_ttl;
                let stats = entry.tiers.entry(tier).or_default();
                stats.record(success, elapsed_ms, now_ms);
                stats.clone()
            };
            self.persist(&key, tier, &updated_stats);
        }
    }

    /// Build a sticky/direct HTTP client with proxy rotation disabled, shared
    /// cookie jars detached, and manual redirect control so every redirect hop
    /// is verified against [`check_navigation_scope`] before sending cookies.
    fn build_auth_http_client(&self) -> Result<HttpClient, FetchError> {
        let mut opts = self.http.options().clone();
        opts.proxy_rotator = None;
        opts.follow_redirects = false;
        opts.cookie_store = false;
        opts.cookie_jar = None;
        HttpClient::new(opts)
            .map(|c| c.without_rate_limit_retries())
            .map_err(FetchError::from)
    }

    async fn send_auth_http_with_scope(
        &self,
        base_request: &HttpRequest,
        grant: &AuthGrant,
        raw_cookies: &[AuthCookie],
        deadline: tokio::time::Instant,
    ) -> Result<(FetchResponse, usize, Option<u64>), FetchError> {
        let client = self.build_auth_http_client()?;
        let follow = self.http.options().follow_redirects;
        let max_redirects = self
            .http
            .options()
            .max_redirects
            .unwrap_or(DEFAULT_AUTH_MAX_REDIRECTS);

        let mut current_url = base_request.url.clone();
        let mut current_method = base_request.method.to_ascii_uppercase();
        let mut last_cookies_sent = 0usize;
        let mut earliest_expiry: Option<u64> = None;

        for hop in 0..=max_redirects {
            check_navigation_scope(grant, &current_url)?;
            let now_s = now_unix_s();
            let (mut cookie_header, sent, exp) =
                build_cookie_header(grant, &current_url, raw_cookies, now_s)?;
            if hop == 0 || sent > 0 {
                last_cookies_sent = sent;
            }
            if let Some(e) = exp {
                earliest_expiry = Some(earliest_expiry.map_or(e, |cur| cur.min(e)));
            }

            let mut hop_req = base_request.clone();
            hop_req.url = current_url.clone();
            hop_req.method = current_method.clone();
            hop_req
                .headers
                .retain(|k, _| !k.eq_ignore_ascii_case("cookie"));
            if let Some(hdr) = cookie_header.take() {
                hop_req.headers.insert("Cookie".to_owned(), hdr);
            }

            let req_result = tokio::time::timeout_at(deadline, client.request(hop_req.clone()))
                .await
                .map_err(|_| overall_timeout_error(self.overall_budget()))
                .and_then(|res| res.map_err(FetchError::from));

            if let Some(mut v) = hop_req.headers.remove("Cookie") {
                v.zeroize();
            }

            let mut resp = match req_result {
                Ok(r) => FetchResponse::from(r),
                Err(mut err) => {
                    redact_cookie_values_in_error(&mut err, raw_cookies);
                    return Err(err);
                }
            };

            check_navigation_scope(grant, &resp.final_url)?;

            let is_redirect = matches!(resp.status, 301 | 302 | 303 | 307 | 308);
            if is_redirect {
                if let Some(loc) = header_value_ci(&resp.headers, "location") {
                    let base_parsed = Url::parse(&current_url).map_err(|e| {
                        FetchError::new(
                            FetchErrorKind::InvalidRequest,
                            format!("invalid URL '{current_url}': {e}"),
                            "Provide a valid http:// or https:// URL",
                        )
                    })?;
                    let next_url = base_parsed
                        .join(loc.trim())
                        .map_err(|e| {
                            crate::auth::auth_scope_error(
                                &grant.domain,
                                &format!("invalid redirect Location: {e}"),
                            )
                        })?
                        .to_string();
                    // Check navigation scope BEFORE dialing next hop (never leak cookies).
                    check_navigation_scope(grant, &next_url)?;
                    if !follow {
                        return Ok((resp, last_cookies_sent, earliest_expiry));
                    }
                    if hop == max_redirects {
                        return Err(FetchError::new(
                            FetchErrorKind::HttpStatus,
                            format!("too many redirects (limit {max_redirects})"),
                            "Check the authenticated target URL for redirect loops",
                        )
                        .with_status(resp.status)
                        .with_final_url(next_url));
                    }
                    if resp.status == 303 {
                        current_method = "GET".to_owned();
                    }
                    current_url = next_url;
                    continue;
                }
            }

            resp.tier = FetchTier::Http;
            return Ok((resp, last_cookies_sent, earliest_expiry));
        }

        unreachable!("redirect loop exits on final hop or non-redirect response")
    }

    async fn read_cookie_stats(
        &self,
        runtime: &AuthRuntime,
        grant: &AuthGrant,
        url: &str,
        deadline: tokio::time::Instant,
    ) -> (usize, Option<u64>) {
        let Ok(Ok(cookies)) = tokio::time::timeout_at(
            deadline,
            runtime
                .provider()
                .get_cookies(&grant.session, &grant.domain),
        )
        .await
        else {
            return (0, None);
        };
        match build_cookie_header(grant, url, &cookies, now_unix_s()) {
            Ok((Some(mut hdr), count, exp)) => {
                hdr.zeroize();
                (count, exp)
            }
            Ok((None, count, exp)) => (count, exp),
            Err(_) => (0, None),
        }
    }

    /// Execute an authenticated acquisition for a granted domain (#122 §3.4–§3.7).
    pub(crate) async fn fetch_authenticated(
        &self,
        mut request: HttpRequest,
        requested_tier: FetchTier,
        allow_browser_escalation: bool,
        runtime: Arc<AuthRuntime>,
        grant: AuthGrant,
    ) -> Result<FetchResponse, FetchError> {
        // 1. Read-only methods only (§3.7).
        enforce_read_only_method(&request.method)?;
        // 2. Initial URL must be inside granted scope (§3.4).
        check_navigation_scope(&grant, &request.url)?;

        let host = domain(&request.url)?;
        let fingerprint = self.effective_fingerprint();
        fingerprint.apply_to_http_request(&mut request);
        let playbook_auth = self
            .match_playbook_for_alternates(&host)
            .and_then(|pb| pb.spec.auth.clone());
        let logged_in_selector = playbook_auth
            .as_ref()
            .and_then(|p| p.logged_in_check.as_deref());

        let budget = self.overall_budget();
        let deadline = tokio::time::Instant::now() + budget;

        // 3. Per-session low-load concurrency & pacing guard (§3.7).
        let _session_permit = runtime
            .acquire_session_permit(&grant.session, deadline)
            .await?;

        let learned = self.learned_auth_tier(&request.url, &grant.session).await;
        let start_with_browser = match requested_tier {
            FetchTier::Browser | FetchTier::Headed => true,
            FetchTier::Http => false,
            FetchTier::Auto => matches!(learned, Some(FetchTier::Browser | FetchTier::Headed)),
        };

        let mut tier_attempts: Vec<TierAttemptTrace> = Vec::new();
        let mut cookies_sent: usize = 0;
        let mut earliest_expiry: Option<u64> = None;
        let mut known_cookies: Vec<AuthCookie> = Vec::new();

        // 4. HTTP tier first (unless `(host, session)` learned Chrome tier or caller asked for Browser).
        if !start_with_browser {
            let started = Instant::now();
            let raw_cookies = tokio::time::timeout_at(
                deadline,
                runtime
                    .provider()
                    .get_cookies(&grant.session, &grant.domain),
            )
            .await
            .map_err(|_| overall_timeout_error(budget))??;
            known_cookies = raw_cookies;

            let (mut resp, sent, exp) = self
                .send_auth_http_with_scope(&request, &grant, &known_cookies, deadline)
                .await?;
            cookies_sent = sent;
            earliest_expiry = exp;
            let ms = started.elapsed().as_millis() as u64;

            match evaluate_auth_response(&grant, &request.method, &resp, logged_in_selector) {
                Ok(()) => {
                    let waf_blocked = self.options.detect_blocks
                        && resp.status == 403
                        && blocked_page(resp.status, &resp.body);
                    if !waf_blocked || !allow_browser_escalation {
                        tier_attempts.push(TierAttemptTrace {
                            tier: FetchTier::Http,
                            outcome: "ok".into(),
                            deadline: None,
                            elapsed_ms: ms,
                        });
                        if (200..300).contains(&resp.status) {
                            self.record_auth_outcome(
                                &request.url,
                                &grant.session,
                                FetchTier::Http,
                                true,
                                ms,
                            )
                            .await;
                        }
                        runtime
                            .store()
                            .record_success(&grant.domain, earliest_expiry)?;
                        resp.tier = FetchTier::Http;
                        resp.tier_attempts = tier_attempts;
                        if resp.fingerprint.is_none() {
                            resp.fingerprint = Some(fingerprint.metadata());
                        }
                        resp.auth = Some(AuthMetadata {
                            session: grant.session.clone(),
                            domain: grant.domain.clone(),
                            cookies_sent,
                            refreshed: false,
                        });
                        return Ok(resp);
                    }
                    self.record_auth_outcome(
                        &request.url,
                        &grant.session,
                        FetchTier::Http,
                        false,
                        ms,
                    )
                    .await;
                    tier_attempts.push(TierAttemptTrace {
                        tier: FetchTier::Http,
                        outcome: "source_refused".into(),
                        deadline: None,
                        elapsed_ms: ms,
                    });
                }
                Err(mut login_err) => {
                    redact_cookie_values_in_error(&mut login_err, &known_cookies);
                    self.record_auth_outcome(
                        &request.url,
                        &grant.session,
                        FetchTier::Http,
                        false,
                        ms,
                    )
                    .await;
                    tier_attempts.push(TierAttemptTrace {
                        tier: FetchTier::Http,
                        outcome: login_err.kind.as_str().into(),
                        deadline: None,
                        elapsed_ms: ms,
                    });
                    if !allow_browser_escalation || login_err.kind != FetchErrorKind::AuthRequired {
                        return Err(login_err);
                    }
                }
            }
        }

        // 5. Dedicated auth Chrome profile tier (never Obscura!).
        // Acquire exclusive advisory lock first (`AuthBusy` on contention).
        let _profile_lock = runtime.store().try_lock_profile(&grant.session)?;
        let browser_tier = if requested_tier == FetchTier::Headed {
            FetchTier::Headed
        } else {
            FetchTier::Browser
        };

        let started = Instant::now();
        let browser_fetch = tokio::time::timeout_at(
            deadline,
            runtime
                .provider()
                .fetch_authenticated(&grant.session, &request.url, &grant),
        )
        .await
        .map_err(|_| overall_timeout_error(budget))?;

        let mut browser_resp = match browser_fetch {
            Ok(r) => r,
            Err(mut err) => {
                redact_cookie_values_in_error(&mut err, &known_cookies);
                return Err(err);
            }
        };
        if let Err(mut scope_err) = check_navigation_scope(&grant, &browser_resp.final_url) {
            redact_cookie_values_in_error(&mut scope_err, &known_cookies);
            return Err(scope_err);
        }

        let ms = started.elapsed().as_millis() as u64;
        match evaluate_auth_response(&grant, &request.method, &browser_resp, logged_in_selector) {
            Ok(()) => {
                if start_with_browser {
                    let (sent, exp) = self
                        .read_cookie_stats(&runtime, &grant, &request.url, deadline)
                        .await;
                    cookies_sent = sent;
                    earliest_expiry = exp;
                }
                tier_attempts.push(TierAttemptTrace {
                    tier: browser_tier,
                    outcome: "ok".into(),
                    deadline: None,
                    elapsed_ms: ms,
                });
                self.record_auth_outcome(&request.url, &grant.session, browser_tier, true, ms)
                    .await;
                runtime
                    .store()
                    .record_success(&grant.domain, earliest_expiry)?;
                browser_resp.tier = browser_tier;
                browser_resp.tier_attempts = tier_attempts;
                if browser_resp.fingerprint.is_none() {
                    browser_resp.fingerprint = Some(fingerprint.metadata());
                }
                browser_resp.auth = Some(AuthMetadata {
                    session: grant.session.clone(),
                    domain: grant.domain.clone(),
                    cookies_sent,
                    refreshed: false,
                });
                return Ok(browser_resp);
            }
            Err(mut login_err) => {
                redact_cookie_values_in_error(&mut login_err, &known_cookies);
                tier_attempts.push(TierAttemptTrace {
                    tier: browser_tier,
                    outcome: login_err.kind.as_str().into(),
                    deadline: None,
                    elapsed_ms: ms,
                });
                if grant.provider.is_none() || login_err.kind != FetchErrorKind::AuthRequired {
                    self.record_auth_outcome(&request.url, &grant.session, browser_tier, false, ms)
                        .await;
                    return Err(login_err);
                }
            }
        }

        // 6. Attempt headless SSO refresh ONCE when `grant.provider.is_some()`.
        let sso_outcome = tokio::time::timeout_at(
            deadline,
            runtime
                .provider()
                .attempt_headless_sso(&grant, playbook_auth.as_ref()),
        )
        .await
        .map_err(|_| overall_timeout_error(budget))?;

        let sso_outcome = match sso_outcome {
            Ok(outcome) => outcome,
            Err(mut err) => {
                redact_cookie_values_in_error(&mut err, &known_cookies);
                return Err(err);
            }
        };

        match sso_outcome {
            SsoAttemptOutcome::Authenticated => {
                let retry_started = Instant::now();
                let retry_res = tokio::time::timeout_at(
                    deadline,
                    runtime
                        .provider()
                        .fetch_authenticated(&grant.session, &request.url, &grant),
                )
                .await
                .map_err(|_| overall_timeout_error(budget))?;

                let mut retry_resp = match retry_res {
                    Ok(r) => r,
                    Err(mut err) => {
                        redact_cookie_values_in_error(&mut err, &known_cookies);
                        return Err(err);
                    }
                };
                if let Err(mut scope_err) = check_navigation_scope(&grant, &retry_resp.final_url) {
                    redact_cookie_values_in_error(&mut scope_err, &known_cookies);
                    return Err(scope_err);
                }
                let retry_ms = retry_started.elapsed().as_millis() as u64;
                if let Err(mut err) =
                    evaluate_auth_response(&grant, &request.method, &retry_resp, logged_in_selector)
                {
                    redact_cookie_values_in_error(&mut err, &known_cookies);
                    self.record_auth_outcome(
                        &request.url,
                        &grant.session,
                        browser_tier,
                        false,
                        retry_ms,
                    )
                    .await;
                    return Err(err);
                }

                // Refresh metadata counts/expiry from updated cookies (values never kept).
                let (sent, exp) = self
                    .read_cookie_stats(&runtime, &grant, &request.url, deadline)
                    .await;
                cookies_sent = sent;
                earliest_expiry = exp;

                tier_attempts.push(TierAttemptTrace {
                    tier: browser_tier,
                    outcome: "ok_refreshed".into(),
                    deadline: None,
                    elapsed_ms: retry_ms,
                });
                self.record_auth_outcome(
                    &request.url,
                    &grant.session,
                    browser_tier,
                    true,
                    retry_ms,
                )
                .await;
                runtime
                    .store()
                    .record_success(&grant.domain, earliest_expiry)?;
                retry_resp.tier = browser_tier;
                retry_resp.tier_attempts = tier_attempts;
                if retry_resp.fingerprint.is_none() {
                    retry_resp.fingerprint = Some(fingerprint.metadata());
                }
                retry_resp.auth = Some(AuthMetadata {
                    session: grant.session.clone(),
                    domain: grant.domain.clone(),
                    cookies_sent,
                    refreshed: true,
                });
                Ok(retry_resp)
            }
            SsoAttemptOutcome::ConsentRequired { reason, url } => {
                let mut err = auth_consent_required_error(
                    &grant.domain,
                    format!(
                        "{} requires interactive user approval: {reason}",
                        grant.domain
                    ),
                    format!("Run: {}", add_command_hint(&grant)),
                )
                .with_final_url(url);
                redact_cookie_values_in_error(&mut err, &known_cookies);
                Err(err)
            }
            SsoAttemptOutcome::AccountSelectionRequired { accounts } => {
                let mut err = auth_consent_required_error(
                    &grant.domain,
                    format!(
                        "multiple accounts ({}) are signed in for {}; refusing to auto-pick",
                        accounts.len(),
                        grant.domain
                    ),
                    format!(
                        "Re-run with --account <email> (e.g. {} --account <email>)",
                        add_command_hint(&grant)
                    ),
                );
                redact_cookie_values_in_error(&mut err, &known_cookies);
                Err(err)
            }
            SsoAttemptOutcome::Expired { reason } => {
                let mut err = auth_required_error(
                    &grant.domain,
                    &grant.session,
                    grant.provider.as_deref(),
                    format!("{} needs a fresh login ({reason})", grant.domain),
                );
                redact_cookie_values_in_error(&mut err, &known_cookies);
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_grant(domain: &str) -> AuthGrant {
        AuthGrant {
            domain: domain.into(),
            session: "default".into(),
            provider: Some("google".into()),
            account: None,
            granted_at_unix_s: 1,
            last_success_at_unix_s: None,
            earliest_cookie_expiry_unix_s: None,
        }
    }

    #[test]
    fn build_cookie_header_enforces_provider_exclusion_secure_path_and_expiry() {
        let grant = test_grant("example.com");
        let now = 1_700_000_000u64;
        let cookies = vec![
            AuthCookie {
                domain: ".example.com".into(),
                name: "sid".into(),
                value: "SECRET_SID".into(),
                path: "/app".into(),
                secure: true,
                expires_unix_s: Some(now + 3600),
            },
            AuthCookie {
                domain: "www.example.com".into(),
                name: "prefs".into(),
                value: "compact".into(),
                path: "/".into(),
                secure: false,
                expires_unix_s: Some(now + 7200),
            },
            AuthCookie {
                domain: ".example.com".into(),
                name: "expired".into(),
                value: "OLD".into(),
                path: "/".into(),
                secure: false,
                expires_unix_s: Some(now),
            },
            AuthCookie {
                domain: ".accounts.google.com".into(),
                name: "GOOGLE_SID".into(),
                value: "NEVER_EXPORT".into(),
                path: "/".into(),
                secure: true,
                expires_unix_s: Some(now + 9999),
            },
            AuthCookie {
                domain: ".example.com".into(),
                name: "bad_ctl".into(),
                value: "a\r\nb".into(),
                path: "/".into(),
                secure: false,
                expires_unix_s: None,
            },
        ];

        // HTTPS matching `/app/doc`: gets `sid` (longer path first) + `prefs`.
        let (hdr, count, exp) =
            build_cookie_header(&grant, "https://www.example.com/app/doc", &cookies, now).unwrap();
        assert_eq!(count, 2);
        assert_eq!(exp, Some(now + 3600));
        assert_eq!(hdr.as_deref(), Some("sid=SECRET_SID; prefs=compact"));

        // Plain HTTP matching `/app/doc`: omits `secure: true` cookie `sid`.
        let (hdr_http, count_http, exp_http) =
            build_cookie_header(&grant, "http://www.example.com/app/doc", &cookies, now).unwrap();
        assert_eq!(count_http, 1);
        assert_eq!(exp_http, Some(now + 7200));
        assert_eq!(hdr_http.as_deref(), Some("prefs=compact"));

        // Path boundary: `/apple` must NOT receive `/app` cookie.
        let (hdr_apple, count_apple, _) =
            build_cookie_header(&grant, "https://www.example.com/apple", &cookies, now).unwrap();
        assert_eq!(count_apple, 1);
        assert_eq!(hdr_apple.as_deref(), Some("prefs=compact"));

        // Redirect to provider host: zero cookies attached.
        let (hdr_idp, count_idp, exp_idp) = build_cookie_header(
            &grant,
            "https://accounts.google.com/o/oauth2/v2/auth",
            &cookies,
            now,
        )
        .unwrap();
        assert_eq!(count_idp, 0);
        assert_eq!(hdr_idp, None);
        assert_eq!(exp_idp, None);
    }

    #[tokio::test]
    async fn session_limiter_enforces_concurrency_and_min_interval() {
        let limiter = Arc::new(SessionLimiter::new(AuthRuntimeConfig {
            max_concurrent_per_session: 2,
            min_interval: Duration::from_millis(30),
        }));
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        let mut handles = Vec::new();
        for _ in 0..3 {
            let lim = Arc::clone(&limiter);
            let act = Arc::clone(&active);
            let max_s = Arc::clone(&max_seen);
            handles.push(tokio::spawn(async move {
                let _permit = lim.acquire(deadline).await.unwrap();
                let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
                max_s.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                act.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert!(max_seen.load(Ordering::SeqCst) <= 2);
        // 3 staggered slots at >=30ms spacing means at least ~60ms before 3rd starts.
        assert!(started.elapsed() >= Duration::from_millis(55));
    }

    #[test]
    fn auth_learning_key_is_distinct_from_anonymous_host_and_other_sessions() {
        let k1 = auth_learning_key("Example.COM", "default");
        let k2 = auth_learning_key("example.com", "work");
        assert_ne!(k1, "example.com");
        assert_ne!(k1, k2);
        assert_eq!(k1, "auth:example.com@default");
    }
}
