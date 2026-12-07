//! Deterministic localhost mock OIDC integration tests for Issue #122 §5
//! (M1 runtime wiring + M2 SSO helper + §3.4–§3.7 security invariants).

use rustscrapling_fetch::{
    build_cookie_header, classify_provider_page, extract_sso_action_url, sso_outcome_for_page,
    AuthBrowserProvider, AuthCookie, AuthCookiesFuture, AuthFetchFuture, AuthGrant, AuthMetadata,
    AuthProvider, AuthRuntime, AuthRuntimeConfig, AuthSsoFuture, AuthStore, BrowserBackend,
    BrowserFuture, FetchError, FetchErrorKind, FetchOptions, FetchResponse, FetchTier, Fetcher,
    PlaybookAuthSpec, SsoAttemptOutcome,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

const SENTINEL_COOKIE: &str = "SECRET_COOKIE_VAL_9f8e7d6c5b4a";
const PROVIDER_COOKIE: &str = "GOOGLE_PROVIDER_SECRET_a1b2c3d4";
const FUTURE_EXPIRY: u64 = 4_102_444_800; // 2100-01-01T00:00:00Z

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempAuthDir(PathBuf);

impl TempAuthDir {
    fn new(label: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-oidc-mock-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    fn store(&self) -> AuthStore {
        AuthStore::open(&self.0)
    }
}

impl Drop for TempAuthDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct ParsedHttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<ParsedHttpRequest> {
    let mut buf = vec![0u8; 8192];
    let mut total = 0usize;
    loop {
        let n = stream.read(&mut buf[total..]).await.ok()?;
        if n == 0 {
            if total == 0 {
                return None;
            }
            break;
        }
        total += n;
        if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total == buf.len() {
            break;
        }
    }
    let raw = String::from_utf8_lossy(&buf[..total]);
    let mut lines = raw.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Some(ParsedHttpRequest {
        method,
        target,
        headers,
    })
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    headers: &[(&str, String)],
    body: &str,
) {
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    resp.push_str(body);
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[derive(Clone)]
enum OidcMode {
    PreAuthorized { code: String },
    ConsentScreen,
    AccountChooser { accounts: Vec<String>, code: String },
    TwoFactorChallenge,
    CaptchaChallenge,
    ReauthPasswordChallenge,
    SessionExpired,
}

struct MockOidcServer {
    addr: SocketAddr,
    consent_approve_hits: Arc<AtomicUsize>,
    authorize_hits: Arc<AtomicUsize>,
}

impl MockOidcServer {
    async fn spawn(mode: OidcMode) -> Self {
        // Bind on 127.0.0.2 so the fake IdP has a distinct hostname from the RP (127.0.0.1).
        let listener = TcpListener::bind("127.0.0.2:0")
            .await
            .expect("bind fake OIDC on 127.0.0.2");
        let addr = listener.local_addr().unwrap();
        let consent_approve_hits = Arc::new(AtomicUsize::new(0));
        let authorize_hits = Arc::new(AtomicUsize::new(0));

        let approve_ctr = Arc::clone(&consent_approve_hits);
        let auth_ctr = Arc::clone(&authorize_hits);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some(req) = read_http_request(&mut stream).await else {
                    continue;
                };
                let parsed = Url::parse(&format!("http://{addr}{}", req.target)).unwrap();
                let path = parsed.path().to_owned();
                let query: HashMap<String, String> = parsed.query_pairs().into_owned().collect();

                if path == "/consent/approve" {
                    approve_ctr.fetch_add(1, Ordering::SeqCst);
                    write_http_response(&mut stream, "200 OK", &[], "approved").await;
                    continue;
                }

                if path == "/authorize" {
                    auth_ctr.fetch_add(1, Ordering::SeqCst);
                    let redirect_uri = query.get("redirect_uri").cloned().unwrap_or_default();
                    match &mode {
                        OidcMode::PreAuthorized { code } => {
                            let loc = format!("{redirect_uri}?code={code}");
                            write_http_response(&mut stream, "302 Found", &[("Location", loc)], "")
                                .await;
                        }
                        OidcMode::ConsentScreen => {
                            let body = r#"<html><body>
                                <div data-email="alice@example.com">Signed in as alice@example.com</div>
                                <h1>Test RP wants to access your Google Account</h1>
                                <p>Review permissions: read profile and email.</p>
                                <form id="consent-form" action="/consent/approve" method="post">
                                    <button type="submit">Allow</button>
                                </form>
                            </body></html>"#;
                            write_http_response(&mut stream, "200 OK", &[], body).await;
                        }
                        OidcMode::AccountChooser { accounts, code } => {
                            if let Some(selected) = query.get("selected_account") {
                                if accounts.iter().any(|a| a.eq_ignore_ascii_case(selected)) {
                                    let loc = format!("{redirect_uri}?code={code}&acct={selected}");
                                    write_http_response(
                                        &mut stream,
                                        "302 Found",
                                        &[("Location", loc)],
                                        "",
                                    )
                                    .await;
                                    continue;
                                }
                            }
                            let items: String = accounts
                                .iter()
                                .map(|acct| format!(r#"<li data-identifier="{acct}">{acct}</li>"#))
                                .collect();
                            let body = format!(
                                r#"<html><body>
                                    <h1>Choose an account</h1>
                                    <ul id="account-chooser">{items}</ul>
                                </body></html>"#
                            );
                            write_http_response(&mut stream, "200 OK", &[], &body).await;
                        }
                        OidcMode::TwoFactorChallenge => {
                            let body = r#"<html><body>
                                <h1>2-Step Verification</h1>
                                <p>Enter the verification code from your authenticator app.</p>
                                <form><input type="text" autocomplete="one-time-code" name="totpPin"></form>
                            </body></html>"#;
                            write_http_response(&mut stream, "200 OK", &[], body).await;
                        }
                        OidcMode::CaptchaChallenge => {
                            let body = r#"<html><body>
                                <h1>Verify you are human</h1>
                                <div class="g-recaptcha" data-sitekey="mock"></div>
                            </body></html>"#;
                            write_http_response(&mut stream, "200 OK", &[], body).await;
                        }
                        OidcMode::ReauthPasswordChallenge => {
                            let body = r#"<html><body>
                                <h1>Verify it's you</h1>
                                <form><input type="password" name="Passwd"></form>
                            </body></html>"#;
                            write_http_response(&mut stream, "200 OK", &[], body).await;
                        }
                        OidcMode::SessionExpired => {
                            let body = r#"<html><body>
                                <h1>Sign in</h1>
                                <form>
                                    <input type="email" name="identifier">
                                    <input type="password" name="Passwd">
                                    <button type="submit">Sign in</button>
                                </form>
                            </body></html>"#;
                            write_http_response(&mut stream, "200 OK", &[], body).await;
                        }
                    }
                    continue;
                }

                write_http_response(&mut stream, "404 Not Found", &[], "not found").await;
            }
        });

        Self {
            addr,
            consent_approve_hits,
            authorize_hits,
        }
    }
}

struct MockRpServer {
    addr: SocketAddr,
    received_cookies: Arc<Mutex<Vec<Option<String>>>>,
    request_count: Arc<AtomicUsize>,
}

impl MockRpServer {
    async fn spawn(
        idp_addr: SocketAddr,
        expected_code: &'static str,
        external_url: Option<String>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake RP on 127.0.0.1");
        let addr = listener.local_addr().unwrap();
        let received_cookies = Arc::new(Mutex::new(Vec::new()));
        let request_count = Arc::new(AtomicUsize::new(0));

        let cookies_log = Arc::clone(&received_cookies);
        let req_ctr = Arc::clone(&request_count);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some(req) = read_http_request(&mut stream).await else {
                    continue;
                };
                req_ctr.fetch_add(1, Ordering::SeqCst);
                let cookie_hdr = req.headers.get("cookie").cloned();
                cookies_log.lock().unwrap().push(cookie_hdr.clone());

                let parsed = Url::parse(&format!("http://{addr}{}", req.target)).unwrap();
                let path = parsed.path().to_owned();
                let query: HashMap<String, String> = parsed.query_pairs().into_owned().collect();

                let has_valid_cookie = cookie_hdr
                    .as_deref()
                    .is_some_and(|c| c.contains(&format!("sid={SENTINEL_COOKIE}")));
                let is_auth_browser = req.headers.get("x-auth-browser").is_some_and(|v| v == "1");

                let login_html = format!(
                    r#"<html><body>
                        <h1>Please sign in</h1>
                        <a data-provider="google" href="http://{idp_addr}/authorize?redirect_uri=http://{addr}/callback">Continue with Google</a>
                        <form><input type="email"><input type="password"></form>
                    </body></html>"#
                );
                let protected_html = r#"<html><body>
                    <nav class="sidebar">Workspace</nav>
                    <article>
                        <h1>Confidential Research Memo</h1>
                        <p>Authenticated article content returned from the relying party server with plenty of readable prose for extraction verification.</p>
                    </article>
                </body></html>"#;

                match path.as_str() {
                    "/protected" => {
                        if has_valid_cookie {
                            write_http_response(&mut stream, "200 OK", &[], protected_html).await;
                        } else {
                            write_http_response(&mut stream, "401 Unauthorized", &[], &login_html)
                                .await;
                        }
                    }
                    "/chrome-only" => {
                        if is_auth_browser {
                            write_http_response(&mut stream, "200 OK", &[], protected_html).await;
                        } else {
                            write_http_response(&mut stream, "401 Unauthorized", &[], &login_html)
                                .await;
                        }
                    }
                    "/login" => {
                        write_http_response(&mut stream, "200 OK", &[], &login_html).await;
                    }
                    "/callback" => {
                        if query.get("code").map(String::as_str) == Some(expected_code) {
                            let set_cookie = format!("sid={SENTINEL_COOKIE}; Path=/; HttpOnly");
                            write_http_response(
                                &mut stream,
                                "200 OK",
                                &[("Set-Cookie", set_cookie)],
                                protected_html,
                            )
                            .await;
                        } else {
                            write_http_response(&mut stream, "401 Unauthorized", &[], &login_html)
                                .await;
                        }
                    }
                    "/redirect-external" => {
                        let target = external_url
                            .clone()
                            .unwrap_or_else(|| "http://127.0.0.2:9/steal".to_owned());
                        write_http_response(&mut stream, "302 Found", &[("Location", target)], "")
                            .await;
                    }
                    "/echo-method" => {
                        let body =
                            format!("<html><body><p>method={}</p></body></html>", req.method);
                        write_http_response(&mut stream, "200 OK", &[], &body).await;
                    }
                    _ => {
                        write_http_response(&mut stream, "404 Not Found", &[], "missing").await;
                    }
                }
            }
        });

        Self {
            addr,
            received_cookies,
            request_count,
        }
    }
}

/// Real loopback HTTP-backed [`AuthBrowserProvider`] exercising `auth_sso`
/// pure selector discovery and provider page classification end-to-end.
struct LocalOidcBrowserProvider {
    rp_login_url: String,
    cookies: Mutex<Vec<AuthCookie>>,
    get_cookies_calls: AtomicUsize,
    fetch_authenticated_calls: AtomicUsize,
    sso_calls: AtomicUsize,
    http: HttpClient,
}

impl LocalOidcBrowserProvider {
    fn new(rp_addr: SocketAddr, initial_cookies: Vec<AuthCookie>) -> Self {
        let http = HttpClient::new(HttpOptions {
            direct: true,
            follow_redirects: false,
            cookie_store: false,
            ..HttpOptions::default()
        })
        .unwrap();
        Self {
            rp_login_url: format!("http://{rp_addr}/login"),
            cookies: Mutex::new(initial_cookies),
            get_cookies_calls: AtomicUsize::new(0),
            fetch_authenticated_calls: AtomicUsize::new(0),
            sso_calls: AtomicUsize::new(0),
            http,
        }
    }
}

impl AuthBrowserProvider for LocalOidcBrowserProvider {
    fn get_cookies<'a>(&'a self, _session: &'a str, _domain: &'a str) -> AuthCookiesFuture<'a> {
        Box::pin(async move {
            self.get_cookies_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.cookies.lock().unwrap().clone())
        })
    }

    fn fetch_authenticated<'a>(
        &'a self,
        _session: &'a str,
        url: &'a str,
        grant: &'a AuthGrant,
    ) -> AuthFetchFuture<'a> {
        Box::pin(async move {
            self.fetch_authenticated_calls
                .fetch_add(1, Ordering::SeqCst);
            let now_s = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let snapshot = self.cookies.lock().unwrap().clone();
            let (cookie_hdr, _, _) = build_cookie_header(grant, url, &snapshot, now_s)?;
            let mut req = HttpRequest::get(url);
            req.headers.insert("X-Auth-Browser".into(), "1".into());
            if let Some(hdr) = cookie_hdr {
                req.headers.insert("Cookie".into(), hdr);
            }
            let resp = self.http.request(req).await.map_err(FetchError::from)?;
            Ok(FetchResponse::new(
                resp.status,
                resp.final_url,
                resp.headers,
                resp.body,
                FetchTier::Browser,
            ))
        })
    }

    fn attempt_headless_sso<'a>(
        &'a self,
        grant: &'a AuthGrant,
        playbook_auth: Option<&'a PlaybookAuthSpec>,
    ) -> AuthSsoFuture<'a> {
        Box::pin(async move {
            self.sso_calls.fetch_add(1, Ordering::SeqCst);
            let provider = grant
                .provider
                .as_deref()
                .and_then(AuthProvider::parse)
                .unwrap_or(AuthProvider::Google);
            let login_url = playbook_auth
                .and_then(|p| p.login_url.as_deref())
                .unwrap_or(&self.rp_login_url)
                .to_owned();

            let login_resp = self
                .http
                .request(HttpRequest::get(&login_url))
                .await
                .map_err(FetchError::from)?;
            let login_html = String::from_utf8_lossy(&login_resp.body).into_owned();

            let Some(mut cur_url) =
                extract_sso_action_url(&login_html, &login_url, provider, playbook_auth)
            else {
                return Ok(SsoAttemptOutcome::Expired {
                    reason: "could not find SSO button on login page".to_owned(),
                });
            };

            for _ in 0..5 {
                let resp = self
                    .http
                    .request(HttpRequest::get(&cur_url))
                    .await
                    .map_err(FetchError::from)?;

                if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                    if let Some((_, loc)) = resp
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                    {
                        cur_url = Url::parse(&cur_url).unwrap().join(loc).unwrap().to_string();
                        continue;
                    }
                }

                let html = String::from_utf8_lossy(&resp.body).into_owned();
                let state = classify_provider_page(&cur_url, &html, grant);
                match sso_outcome_for_page(state, &cur_url, grant) {
                    Ok(None) => {
                        // ReturnedToSite: extract issued `Set-Cookie: sid=...` into profile.
                        for (k, v) in &resp.headers {
                            if k.eq_ignore_ascii_case("set-cookie") {
                                if let Some(pair) = v.split(';').next() {
                                    if let Some((name, value)) = pair.split_once('=') {
                                        let mut guard = self.cookies.lock().unwrap();
                                        guard.retain(|c| c.name != name.trim());
                                        guard.push(AuthCookie {
                                            domain: grant.domain.clone(),
                                            name: name.trim().to_owned(),
                                            value: value.trim().to_owned(),
                                            path: "/".to_owned(),
                                            secure: false,
                                            expires_unix_s: Some(FUTURE_EXPIRY),
                                        });
                                    }
                                }
                            }
                        }
                        return Ok(SsoAttemptOutcome::Authenticated);
                    }
                    Ok(Some(chosen_account)) => {
                        let mut next = Url::parse(&cur_url).unwrap();
                        next.query_pairs_mut()
                            .append_pair("selected_account", &chosen_account);
                        cur_url = next.to_string();
                    }
                    Err(stop_outcome) => {
                        // ConsentScreen / InteractiveChallenge / AccountSelectionRequired / Expired
                        return Ok(stop_outcome);
                    }
                }
            }

            Ok(SsoAttemptOutcome::Expired {
                reason: "SSO redirect limit exceeded".to_owned(),
            })
        })
    }
}

struct PanicAnonBrowser {
    calls: Arc<AtomicUsize>,
}

impl BrowserBackend for PanicAnonBrowser {
    fn fetch<'a>(&'a self, _url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(FetchError::new(
                FetchErrorKind::Browser,
                "anonymous/Obscura browser must never be used for authenticated fetches",
                "",
            ))
        })
    }
}

fn fast_config() -> AuthRuntimeConfig {
    AuthRuntimeConfig {
        max_concurrent_per_session: 2,
        min_interval: Duration::ZERO,
    }
}

fn build_fetcher(runtime: Arc<AuthRuntime>) -> Fetcher {
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..HttpOptions::default()
    })
    .unwrap();
    Fetcher::new(client, FetchOptions::default()).with_auth(runtime)
}

fn provider_cookie() -> AuthCookie {
    AuthCookie {
        domain: ".accounts.google.com".into(),
        name: "SID".into(),
        value: PROVIDER_COOKIE.into(),
        path: "/".into(),
        secure: true,
        expires_unix_s: Some(FUTURE_EXPIRY),
    }
}

#[tokio::test]
async fn preauthorized_sso_refreshes_expired_cookie_without_user_interaction() {
    let dir = TempAuthDir::new("preauth");
    let store = dir.store();
    store
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();

    let oidc = MockOidcServer::spawn(OidcMode::PreAuthorized {
        code: "GOOD_CODE_1".into(),
    })
    .await;
    let rp = MockRpServer::spawn(oidc.addr, "GOOD_CODE_1", None).await;

    let initial_cookies = vec![
        AuthCookie {
            domain: "127.0.0.1".into(),
            name: "sid".into(),
            value: "EXPIRED_TOKEN_000".into(),
            path: "/".into(),
            secure: false,
            expires_unix_s: Some(1), // expired
        },
        provider_cookie(),
    ];
    let provider = Arc::new(LocalOidcBrowserProvider::new(rp.addr, initial_cookies));
    let runtime = Arc::new(AuthRuntime::with_config(
        store.clone(),
        provider.clone(),
        fast_config(),
    ));
    let anon_calls = Arc::new(AtomicUsize::new(0));
    let fetcher = build_fetcher(runtime).with_browser(Arc::new(PanicAnonBrowser {
        calls: Arc::clone(&anon_calls),
    }));

    let url = format!("http://{}/protected", rp.addr);
    let resp = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("pre-authorized headless SSO should succeed");

    assert_eq!(resp.status, 200);
    assert!(String::from_utf8_lossy(&resp.body).contains("Confidential Research Memo"));
    assert_eq!(
        resp.auth,
        Some(AuthMetadata {
            session: "default".into(),
            domain: "127.0.0.1".into(),
            cookies_sent: 1,
            refreshed: true,
        })
    );
    assert_eq!(provider.sso_calls.load(Ordering::SeqCst), 1);
    assert_eq!(oidc.authorize_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        anon_calls.load(Ordering::SeqCst),
        0,
        "anonymous/Obscura browser must never run for granted domains"
    );

    let grant = store.get_grant("127.0.0.1").unwrap().unwrap();
    assert!(grant.last_success_at_unix_s.is_some());
    assert_eq!(grant.earliest_cookie_expiry_unix_s, Some(FUTURE_EXPIRY));
}

#[tokio::test]
async fn valid_http_cookie_succeeds_without_browser_and_strips_provider_and_secure_cookies() {
    let dir = TempAuthDir::new("http-ok");
    let store = dir.store();
    store
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();

    let oidc = MockOidcServer::spawn(OidcMode::SessionExpired).await;
    let rp = MockRpServer::spawn(oidc.addr, "UNUSED", None).await;

    let cookies = vec![
        AuthCookie {
            domain: "127.0.0.1".into(),
            name: "sid".into(),
            value: SENTINEL_COOKIE.into(),
            path: "/".into(),
            secure: false,
            expires_unix_s: Some(FUTURE_EXPIRY),
        },
        AuthCookie {
            domain: "127.0.0.1".into(),
            name: "https_only".into(),
            value: "HTTPS_ONLY_SECRET_777".into(),
            path: "/".into(),
            secure: true, // MUST be omitted over http://
            expires_unix_s: Some(FUTURE_EXPIRY),
        },
        provider_cookie(),
    ];
    let provider = Arc::new(LocalOidcBrowserProvider::new(rp.addr, cookies));
    let runtime = Arc::new(AuthRuntime::with_config(
        store,
        provider.clone(),
        fast_config(),
    ));
    let fetcher = build_fetcher(runtime);

    let url = format!("http://{}/protected", rp.addr);
    let resp = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("HTTP tier with valid cookie should succeed");

    assert_eq!(resp.status, 200);
    assert_eq!(resp.tier, FetchTier::Http);
    assert_eq!(
        resp.auth,
        Some(AuthMetadata {
            session: "default".into(),
            domain: "127.0.0.1".into(),
            cookies_sent: 1,
            refreshed: false,
        })
    );
    assert_eq!(provider.fetch_authenticated_calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.sso_calls.load(Ordering::SeqCst), 0);

    let seen = rp.received_cookies.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let hdr = seen[0].as_deref().unwrap();
    assert!(hdr.contains(&format!("sid={SENTINEL_COOKIE}")));
    assert!(!hdr.contains(PROVIDER_COOKIE), "provider cookie leaked!");
    assert!(
        !hdr.contains("HTTPS_ONLY_SECRET_777"),
        "secure cookie sent over plain HTTP!"
    );
}

#[tokio::test]
async fn consent_screen_stops_without_clicking_and_returns_auth_consent_required() {
    let dir = TempAuthDir::new("consent");
    let store = dir.store();
    store
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();

    let oidc = MockOidcServer::spawn(OidcMode::ConsentScreen).await;
    let rp = MockRpServer::spawn(oidc.addr, "NEVER", None).await;
    let provider = Arc::new(LocalOidcBrowserProvider::new(
        rp.addr,
        vec![provider_cookie()],
    ));
    let runtime = Arc::new(AuthRuntime::with_config(
        store,
        provider.clone(),
        fast_config(),
    ));
    let fetcher = build_fetcher(runtime);

    let err = fetcher
        .fetch(
            HttpRequest::get(format!("http://{}/protected", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .expect_err("consent screen must fail closed");

    assert_eq!(err.kind, FetchErrorKind::AuthConsentRequired);
    assert_eq!(
        oidc.consent_approve_hits.load(Ordering::SeqCst),
        0,
        "consent screen MUST NEVER be auto-clicked"
    );
    assert_eq!(provider.sso_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn multiple_accounts_refuse_auto_pick_unless_explicit_account_is_configured() {
    let accounts = vec!["alice@example.com".into(), "bob@example.com".into()];
    let oidc = MockOidcServer::spawn(OidcMode::AccountChooser {
        accounts: accounts.clone(),
        code: "MULTI_OK".into(),
    })
    .await;
    let rp = MockRpServer::spawn(oidc.addr, "MULTI_OK", None).await;

    // 1. Multiple accounts without `--account` → AuthConsentRequired (D-063).
    let dir = TempAuthDir::new("multi-none");
    let store = dir.store();
    store
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();
    let provider = Arc::new(LocalOidcBrowserProvider::new(rp.addr, vec![]));
    let fetcher = build_fetcher(Arc::new(AuthRuntime::with_config(
        store,
        provider,
        fast_config(),
    )));
    let err = fetcher
        .fetch(
            HttpRequest::get(format!("http://{}/protected", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .expect_err("must not auto-pick between multiple accounts");
    assert_eq!(err.kind, FetchErrorKind::AuthConsentRequired);

    // 2. Explicit `--account bob@example.com` succeeds.
    let dir2 = TempAuthDir::new("multi-explicit");
    let store2 = dir2.store();
    store2
        .grant_domain(
            "127.0.0.1",
            "default",
            Some(AuthProvider::Google),
            Some("bob@example.com"),
        )
        .unwrap();
    let provider2 = Arc::new(LocalOidcBrowserProvider::new(rp.addr, vec![]));
    let fetcher2 = build_fetcher(Arc::new(AuthRuntime::with_config(
        store2,
        provider2,
        fast_config(),
    )));
    let resp = fetcher2
        .fetch(
            HttpRequest::get(format!("http://{}/protected", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .expect("explicit --account should succeed");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.auth.as_ref().map(|a| a.refreshed), Some(true));

    // 3. Single account auto-selects cleanly.
    let oidc_single = MockOidcServer::spawn(OidcMode::AccountChooser {
        accounts: vec!["solo@example.com".into()],
        code: "SOLO_OK".into(),
    })
    .await;
    let rp_single = MockRpServer::spawn(oidc_single.addr, "SOLO_OK", None).await;
    let dir3 = TempAuthDir::new("single-auto");
    let store3 = dir3.store();
    store3
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();
    let provider3 = Arc::new(LocalOidcBrowserProvider::new(rp_single.addr, vec![]));
    let fetcher3 = build_fetcher(Arc::new(AuthRuntime::with_config(
        store3,
        provider3,
        fast_config(),
    )));
    let resp3 = fetcher3
        .fetch(
            HttpRequest::get(format!("http://{}/protected", rp_single.addr)),
            FetchTier::Auto,
        )
        .await
        .expect("single account should auto-select");
    assert_eq!(resp3.status, 200);
    assert_eq!(resp3.auth.as_ref().map(|a| a.refreshed), Some(true));
}

#[tokio::test]
async fn interactive_challenges_stop_with_auth_consent_required() {
    for (label, mode) in [
        ("2fa", OidcMode::TwoFactorChallenge),
        ("captcha", OidcMode::CaptchaChallenge),
        ("reauth", OidcMode::ReauthPasswordChallenge),
    ] {
        let dir = TempAuthDir::new(label);
        let store = dir.store();
        store
            .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
            .unwrap();
        let oidc = MockOidcServer::spawn(mode).await;
        let rp = MockRpServer::spawn(oidc.addr, "NEVER", None).await;
        let provider = Arc::new(LocalOidcBrowserProvider::new(rp.addr, vec![]));
        let fetcher = build_fetcher(Arc::new(AuthRuntime::with_config(
            store,
            provider,
            fast_config(),
        )));

        let err = fetcher
            .fetch(
                HttpRequest::get(format!("http://{}/protected", rp.addr)),
                FetchTier::Auto,
            )
            .await
            .expect_err("interactive challenge must stop");
        assert_eq!(
            err.kind,
            FetchErrorKind::AuthConsentRequired,
            "challenge={label}"
        );
    }
}

#[tokio::test]
async fn expired_site_and_provider_session_returns_auth_required_with_hint() {
    let dir = TempAuthDir::new("both-expired");
    let store = dir.store();
    store
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();

    let oidc = MockOidcServer::spawn(OidcMode::SessionExpired).await;
    let rp = MockRpServer::spawn(oidc.addr, "NEVER", None).await;
    let provider = Arc::new(LocalOidcBrowserProvider::new(rp.addr, vec![]));
    let fetcher = build_fetcher(Arc::new(AuthRuntime::with_config(
        store,
        provider.clone(),
        fast_config(),
    )));

    let err = fetcher
        .fetch(
            HttpRequest::get(format!("http://{}/protected", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .expect_err("expired provider session must return AuthRequired");

    assert_eq!(err.kind, FetchErrorKind::AuthRequired);
    assert!(
        err.hint
            .contains("Run: rustscrapling auth add 127.0.0.1 --via google"),
        "unexpected hint: {}",
        err.hint
    );
    assert_eq!(provider.sso_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn ungranted_domain_sends_zero_cookies_and_never_calls_auth_provider() {
    let dir = TempAuthDir::new("ungranted");
    let store = dir.store();
    // Grant ONLY 127.0.0.1; leave 127.0.0.2 ungranted.
    store
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();

    let listener = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let ungranted_addr = listener.local_addr().unwrap();
    let seen_cookie = Arc::new(Mutex::new(None::<String>));
    let seen_clone = Arc::clone(&seen_cookie);

    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            if let Some(req) = read_http_request(&mut stream).await {
                *seen_clone.lock().unwrap() = req.headers.get("cookie").cloned();
                let body = "<html><body><article><h1>Public Page</h1><p>Open public content without authentication requirements for anonymous HTTP tier retrieval.</p></article></body></html>";
                write_http_response(&mut stream, "200 OK", &[], body).await;
            }
        }
    });

    let provider = Arc::new(LocalOidcBrowserProvider::new(
        "127.0.0.1:1".parse().unwrap(),
        vec![AuthCookie {
            domain: "127.0.0.1".into(),
            name: "sid".into(),
            value: SENTINEL_COOKIE.into(),
            path: "/".into(),
            secure: false,
            expires_unix_s: Some(FUTURE_EXPIRY),
        }],
    ));
    let fetcher = build_fetcher(Arc::new(AuthRuntime::with_config(
        store,
        provider.clone(),
        fast_config(),
    )));

    let resp = fetcher
        .fetch(
            HttpRequest::get(format!("http://{ungranted_addr}/public")),
            FetchTier::Auto,
        )
        .await
        .expect("ungranted domain fetches anonymously");

    assert_eq!(resp.status, 200);
    assert!(resp.auth.is_none());
    assert!(
        seen_cookie.lock().unwrap().is_none(),
        "ungranted domain must receive ZERO Cookie headers"
    );
    assert_eq!(provider.get_cookies_calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.fetch_authenticated_calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.sso_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn secret_cookie_value_never_leaks_in_metadata_errors_debug_or_grants_json() {
    let dir = TempAuthDir::new("no-leak");
    let store = dir.store();
    store
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();

    let cookie = AuthCookie {
        domain: "127.0.0.1".into(),
        name: "sid".into(),
        value: SENTINEL_COOKIE.into(),
        path: "/".into(),
        secure: false,
        expires_unix_s: Some(FUTURE_EXPIRY),
    };
    assert!(!format!("{cookie:?}").contains(SENTINEL_COOKIE));

    // Success path (HTTP tier)
    let oidc = MockOidcServer::spawn(OidcMode::SessionExpired).await;
    let rp = MockRpServer::spawn(oidc.addr, "UNUSED", None).await;
    let provider = Arc::new(LocalOidcBrowserProvider::new(
        rp.addr,
        vec![cookie.clone(), provider_cookie()],
    ));
    let fetcher = build_fetcher(Arc::new(AuthRuntime::with_config(
        store.clone(),
        provider,
        fast_config(),
    )));

    let resp = fetcher
        .fetch(
            HttpRequest::get(format!("http://{}/protected", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .unwrap();

    let auth_dbg = format!("{:?}", resp.auth);
    let auth_json = serde_json::to_string(&resp.auth).unwrap();
    let headers_dbg = format!("{:?}", resp.headers);
    let grants_text = std::fs::read_to_string(store.grants_path()).unwrap();

    for (where_str, hay) in [
        ("AuthMetadata Debug", auth_dbg.as_str()),
        ("AuthMetadata JSON", auth_json.as_str()),
        ("response headers", headers_dbg.as_str()),
        ("grants.json", grants_text.as_str()),
    ] {
        assert!(
            !hay.contains(SENTINEL_COOKIE),
            "sentinel cookie leaked into {where_str}: {hay}"
        );
        assert!(
            !hay.contains(PROVIDER_COOKIE),
            "provider cookie leaked into {where_str}: {hay}"
        );
    }

    // Error paths (AuthRequired, AuthScope)
    let bad_provider = Arc::new(LocalOidcBrowserProvider::new(
        rp.addr,
        vec![AuthCookie {
            domain: "127.0.0.1".into(),
            name: "other".into(),
            value: SENTINEL_COOKIE.into(),
            path: "/".into(),
            secure: false,
            expires_unix_s: Some(FUTURE_EXPIRY),
        }],
    ));
    let err_fetcher = build_fetcher(Arc::new(AuthRuntime::with_config(
        store,
        bad_provider,
        fast_config(),
    )));
    let auth_err = err_fetcher
        .fetch(
            HttpRequest::get(format!("http://{}/protected", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .unwrap_err();
    assert!(!format!("{auth_err:?}").contains(SENTINEL_COOKIE));

    let scope_err = err_fetcher
        .fetch(
            HttpRequest::new("POST", format!("http://{}/protected", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .unwrap_err();
    assert_eq!(scope_err.kind, FetchErrorKind::AuthScope);
    assert!(!format!("{scope_err:?}").contains(SENTINEL_COOKIE));
}

#[tokio::test]
async fn security_invariants_methods_redirects_tier_isolation_and_profile_lock() {
    let dir = TempAuthDir::new("invariants");
    let store = dir.store();
    store
        .grant_domain("127.0.0.1", "default", Some(AuthProvider::Google), None)
        .unwrap();

    // External ungranted listener that MUST NEVER be dialed on redirect.
    let ext_listener = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let ext_addr = ext_listener.local_addr().unwrap();
    let ext_hits = Arc::new(AtomicUsize::new(0));
    let ext_hits_bg = Arc::clone(&ext_hits);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = ext_listener.accept().await {
            ext_hits_bg.fetch_add(1, Ordering::SeqCst);
            let _ = read_http_request(&mut stream).await;
            write_http_response(&mut stream, "200 OK", &[], "stolen").await;
        }
    });

    let oidc = MockOidcServer::spawn(OidcMode::SessionExpired).await;
    let rp = MockRpServer::spawn(
        oidc.addr,
        "UNUSED",
        Some(format!("http://{ext_addr}/steal")),
    )
    .await;

    let provider = Arc::new(LocalOidcBrowserProvider::new(
        rp.addr,
        vec![AuthCookie {
            domain: "127.0.0.1".into(),
            name: "sid".into(),
            value: SENTINEL_COOKIE.into(),
            path: "/".into(),
            secure: false,
            expires_unix_s: Some(FUTURE_EXPIRY),
        }],
    ));
    let fetcher = build_fetcher(Arc::new(AuthRuntime::with_config(
        store.clone(),
        provider.clone(),
        fast_config(),
    )));

    // 1. Non-read-only methods refused with AuthScope without calling server/provider.
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let err = fetcher
            .fetch(
                HttpRequest::new(method, format!("http://{}/echo-method", rp.addr)),
                FetchTier::Auto,
            )
            .await
            .expect_err("mutation method must be refused");
        assert_eq!(err.kind, FetchErrorKind::AuthScope, "method={method}");
    }
    assert_eq!(rp.request_count.load(Ordering::SeqCst), 0);
    assert_eq!(provider.get_cookies_calls.load(Ordering::SeqCst), 0);

    // 2. Redirect escaping `grant.domain` refused with AuthScope & zero requests to external host.
    let redir_err = fetcher
        .fetch(
            HttpRequest::get(format!("http://{}/redirect-external", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .expect_err("external redirect must fail with AuthScope");
    assert_eq!(redir_err.kind, FetchErrorKind::AuthScope);
    assert_eq!(
        ext_hits.load(Ordering::SeqCst),
        0,
        "external ungranted host must never be contacted on redirect"
    );

    // 3. Active profile lock returns AuthBusy when Chrome tier is needed.
    let lock_guard = store.try_lock_profile("default").unwrap();
    let busy_err = fetcher
        .fetch(
            HttpRequest::get(format!("http://{}/chrome-only", rp.addr)),
            FetchTier::Auto,
        )
        .await
        .expect_err("locked auth profile must return AuthBusy");
    assert_eq!(busy_err.kind, FetchErrorKind::AuthBusy);
    drop(lock_guard);

    // 4. `(host, session)` tier learning isolated from anonymous `host` and other sessions.
    let chrome_url = format!("http://{}/chrome-only", rp.addr);
    let ok_resp = fetcher
        .fetch(HttpRequest::get(&chrome_url), FetchTier::Auto)
        .await
        .expect("Chrome tier should succeed once lock released");
    assert_eq!(ok_resp.tier, FetchTier::Browser);
    assert_eq!(
        fetcher.learned_auth_tier(&chrome_url, "default").await,
        Some(FetchTier::Browser)
    );
    assert_eq!(
        fetcher.learned_tier(&chrome_url).await,
        None,
        "anonymous host learning must stay isolated from (host, session)"
    );
    assert_eq!(
        fetcher.learned_auth_tier(&chrome_url, "work").await,
        None,
        "other auth session learning must stay isolated"
    );
}
