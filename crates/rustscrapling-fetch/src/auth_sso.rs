//! Pure SSO button discovery and identity-provider page classification
//! (Issue #122 M2 §3.3, D-063).
//!
//! Security invariants:
//! - OAuth/OIDC permission consent screens (`ProviderPageState::ConsentScreen`)
//!   are **never** auto-clicked; callers must stop and surface
//!   `FetchErrorKind::AuthConsentRequired`.
//! - Interactive challenges (re-auth password prompt, 2FA/OTP, passkey, CAPTCHA)
//!   always hand off to the user (`AuthConsentRequired`).
//! - Multi-account choosers (`ProviderPageState::AccountChooser`) pair with
//!   [`crate::auth::select_account`] and **never** auto-pick when more than one
//!   account is signed in without an explicit `--account` grant field (D-063).

use crate::auth::{host_matches_domain, select_account, AuthGrant, AuthProvider, PlaybookAuthSpec};
use crate::auth_runtime::SsoAttemptOutcome;
use crate::login_wall::has_main_password_input;
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use url::Url;

/// Priority tier from which an SSO button candidate originated (#122 §3.3).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SsoCandidateSource {
    /// Explicit per-site selector from `playbook.auth.sso[provider]`.
    Playbook,
    /// Known provider widget or DOM marker (e.g. `div.g_id_signin`).
    ProviderMarker,
    /// Localized EN/JA visible button label fallback.
    ButtonText,
}

/// Ordered candidate used to locate an SSO login trigger on a relying-party page.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct SsoButtonCandidate {
    pub source: SsoCandidateSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_hint: Option<String>,
}

impl SsoButtonCandidate {
    pub fn from_selector(source: SsoCandidateSource, selector: impl Into<String>) -> Self {
        Self {
            source,
            selector: Some(selector.into()),
            text_hint: None,
        }
    }

    pub fn from_text_hint(hint: impl Into<String>) -> Self {
        Self {
            source: SsoCandidateSource::ButtonText,
            selector: None,
            text_hint: Some(hint.into()),
        }
    }
}

/// Classified state of a page observed during an SSO transition (#122 §3.3).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProviderPageState {
    /// Navigated back to `grant.domain` (or a subdomain of it).
    ReturnedToSite,
    /// Provider displays an account picker listing signed-in accounts.
    /// Pair with [`crate::auth::select_account`] — never auto-pick multiple
    /// accounts (D-063).
    AccountChooser { accounts: Vec<String> },
    /// OAuth/OIDC permission consent screen. **NEVER auto-click** — always stop
    /// and surface `FetchErrorKind::AuthConsentRequired`.
    ConsentScreen,
    /// Interactive verification required (re-auth password prompt, 2FA/OTP,
    /// passkey/security key, or CAPTCHA) → `FetchErrorKind::AuthConsentRequired`.
    InteractiveChallenge { reason: String },
    /// Provider session is missing or expired (fresh sign-in form) →
    /// `FetchErrorKind::AuthRequired`.
    LoginForm,
}

/// Return ordered SSO button discovery candidates for `provider` (#122 §3.3):
/// 1. Playbook `auth.sso[provider]` override (if provided and non-empty),
/// 2. Known provider DOM markers (Google Identity Services, Microsoft, GitHub, Apple),
/// 3. Localized EN/JA button text hints.
pub fn sso_button_candidates(
    provider: AuthProvider,
    playbook_auth: Option<&PlaybookAuthSpec>,
) -> Vec<SsoButtonCandidate> {
    let mut out = Vec::new();
    let mut seen_selectors = HashSet::new();

    // 1. Playbook `auth.sso[provider]` (highest priority).
    if let Some(spec) = playbook_auth {
        for (key, sel) in &spec.sso {
            if AuthProvider::parse(key) == Some(provider) {
                let trimmed = sel.trim();
                if !trimmed.is_empty() && seen_selectors.insert(trimmed.to_owned()) {
                    out.push(SsoButtonCandidate::from_selector(
                        SsoCandidateSource::Playbook,
                        trimmed,
                    ));
                }
            }
        }
    }

    // 2. Known provider DOM markers.
    let markers: &[&str] = match provider {
        AuthProvider::Google => &[
            "div.g_id_signin",
            "[data-provider=\"google\"]",
            "[data-provider=\"Google\"]",
            "[data-oauth-provider=\"google\"]",
            "iframe[src*=\"accounts.google.com/gsi/button\"]",
            "a[href*=\"accounts.google.com/o/oauth2\"]",
            "a[href*=\"/auth/google\"]",
            "a[href*=\"/oauth/google\"]",
            "button[class*=\"google-signin\"]",
            "button[class*=\"google-login\"]",
            ".google-signin",
        ],
        AuthProvider::Microsoft => &[
            "[data-provider=\"microsoft\"]",
            "[data-provider=\"Microsoft\"]",
            "[data-oauth-provider=\"microsoft\"]",
            "a[href*=\"login.microsoftonline.com\"]",
            "a[href*=\"login.live.com\"]",
            "a[href*=\"/auth/microsoft\"]",
            "button[class*=\"microsoft-signin\"]",
            "button[class*=\"microsoft-login\"]",
            ".microsoft-signin",
        ],
        AuthProvider::Github => &[
            "[data-provider=\"github\"]",
            "[data-provider=\"GitHub\"]",
            "[data-oauth-provider=\"github\"]",
            "a[href*=\"github.com/login/oauth\"]",
            "a[href*=\"/auth/github\"]",
            "button[class*=\"github-signin\"]",
            "button[class*=\"github-login\"]",
            ".github-signin",
        ],
        AuthProvider::Apple => &[
            "#appleid-signin",
            "div.appleid-signin",
            "[data-provider=\"apple\"]",
            "[data-provider=\"Apple\"]",
            "[data-oauth-provider=\"apple\"]",
            "a[href*=\"appleid.apple.com/auth/authorize\"]",
            "a[href*=\"/auth/apple\"]",
            "button[class*=\"apple-signin\"]",
            "button[class*=\"apple-login\"]",
            ".apple-signin",
        ],
    };
    for &marker in markers {
        if seen_selectors.insert(marker.to_owned()) {
            out.push(SsoButtonCandidate::from_selector(
                SsoCandidateSource::ProviderMarker,
                marker,
            ));
        }
    }

    // 3. EN/JA button text hints.
    let hints: &[&str] = match provider {
        AuthProvider::Google => &[
            "Continue with Google",
            "Sign in with Google",
            "Log in with Google",
            "Login with Google",
            "Google でログイン",
            "Googleでログイン",
            "Google で続行",
            "Googleで続行",
            "Google アカウントでログイン",
            "Googleアカウントでログイン",
        ],
        AuthProvider::Microsoft => &[
            "Continue with Microsoft",
            "Sign in with Microsoft",
            "Log in with Microsoft",
            "Login with Microsoft",
            "Microsoft でログイン",
            "Microsoftでログイン",
            "Microsoft で続行",
            "Microsoftで続行",
            "Microsoft アカウントでサインイン",
        ],
        AuthProvider::Github => &[
            "Continue with GitHub",
            "Sign in with GitHub",
            "Log in with GitHub",
            "Login with GitHub",
            "GitHub でログイン",
            "GitHubでログイン",
            "GitHub で続行",
            "GitHubで続行",
        ],
        AuthProvider::Apple => &[
            "Continue with Apple",
            "Sign in with Apple",
            "Log in with Apple",
            "Login with Apple",
            "Apple でサインイン",
            "Appleでサインイン",
            "Apple でログイン",
            "Appleでログイン",
            "Apple で続行",
            "Appleで続行",
        ],
    };
    for &hint in hints {
        out.push(SsoButtonCandidate::from_text_hint(hint));
    }

    out
}

/// Resolve the target SSO initiation URL from a relying-party login HTML page
/// by walking [`sso_button_candidates`] in priority order.
pub fn extract_sso_action_url(
    html: &str,
    base_url: &str,
    provider: AuthProvider,
    playbook_auth: Option<&PlaybookAuthSpec>,
) -> Option<String> {
    let base = Url::parse(base_url).ok()?;
    let dom = parse_html(html, &Html5Options::default()).ok()?;
    let candidates = sso_button_candidates(provider, playbook_auth);

    for candidate in &candidates {
        if let Some(selector) = candidate.selector.as_deref() {
            if let Ok(matches) = css(&dom, dom.root, selector) {
                for sel in matches {
                    if let Selection::Element(id) = sel {
                        if let Some(raw) = element_action_target(&dom, id) {
                            if let Ok(resolved) = base.join(&raw) {
                                if matches!(resolved.scheme(), "http" | "https") {
                                    return Some(resolved.to_string());
                                }
                            }
                        }
                    }
                }
            }
        } else if let Some(hint) = candidate.text_hint.as_deref() {
            let hint_norm = normalize_ws_lower(hint);
            for id in dom.descendants_or_self(dom.root) {
                let node = dom.node(id);
                if node.kind != NodeKind::Element {
                    continue;
                }
                let is_clickable = matches!(node.tag.as_ref(), "a" | "button")
                    || dom.attr(id, "role").is_some_and(|r| {
                        r.eq_ignore_ascii_case("button") || r.eq_ignore_ascii_case("link")
                    });
                if !is_clickable {
                    continue;
                }
                let label = normalize_ws_lower(&dom.text_content(id));
                let aria = dom
                    .attr(id, "aria-label")
                    .map(normalize_ws_lower)
                    .unwrap_or_default();
                if label.contains(&hint_norm) || aria.contains(&hint_norm) {
                    if let Some(raw) = element_action_target(&dom, id) {
                        if let Ok(resolved) = base.join(&raw) {
                            if matches!(resolved.scheme(), "http" | "https") {
                                return Some(resolved.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Classify a page visited during an SSO login or refresh flow (#122 §3.3).
///
/// Precedence (fail-closed):
/// 1. `ReturnedToSite` when `url`'s host matches `grant.domain`.
/// 2. `ConsentScreen` (**checked before `AccountChooser`** so an email address
///    shown on a consent page never gets mistaken for an account picker).
/// 3. `InteractiveChallenge` (CAPTCHA, 2FA/OTP/passkey, or re-auth password).
/// 4. `AccountChooser` (extracting deduplicated account identifiers).
/// 5. `LoginForm` (expired provider session / fresh sign-in fallback).
pub fn classify_provider_page(url: &str, html: &str, grant: &AuthGrant) -> ProviderPageState {
    let parsed = Url::parse(url).ok();
    if let Some(ref u) = parsed {
        if let Some(host) = u.host_str() {
            if host_matches_domain(host, &grant.domain) {
                return ProviderPageState::ReturnedToSite;
            }
        }
    }

    let path_lower = parsed
        .as_ref()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    let html_lower = html.to_ascii_lowercase();
    let dom = parse_html(html, &Html5Options::default()).ok();
    let visible_lower = dom
        .as_ref()
        .map(|d| normalize_ws_lower(&visible_body_text(d)))
        .unwrap_or_else(|| normalize_ws_lower(html));

    // 1. OAuth/OIDC permission consent screen — NEVER auto-click.
    if is_consent_screen(&path_lower, &html_lower, &visible_lower, dom.as_ref()) {
        return ProviderPageState::ConsentScreen;
    }

    // 2. Interactive challenges (CAPTCHA, 2FA/OTP/passkey, re-auth password).
    if let Some(reason) =
        detect_interactive_challenge(&path_lower, &html_lower, &visible_lower, html, dom.as_ref())
    {
        return ProviderPageState::InteractiveChallenge { reason };
    }

    // 3. Account chooser (never auto-pick when multiple accounts exist; D-063).
    if let Some(accounts) = extract_account_chooser(&path_lower, &visible_lower, html, dom.as_ref())
    {
        return ProviderPageState::AccountChooser { accounts };
    }

    // 4. Fresh sign-in form / expired provider session.
    ProviderPageState::LoginForm
}

/// Convert a [`ProviderPageState`] into a [`SsoAttemptOutcome`] enforcing D-063
/// account selection and fail-closed consent/challenge rules.
///
/// Note: `AccountChooser` returns `Ok(Some(chosen_account))` when the caller
/// may proceed by clicking that single unambiguously selected account, or
/// `Err(SsoAttemptOutcome)` when the flow must stop immediately.
pub fn sso_outcome_for_page(
    state: ProviderPageState,
    page_url: &str,
    grant: &AuthGrant,
) -> Result<Option<String>, SsoAttemptOutcome> {
    match state {
        ProviderPageState::ReturnedToSite => Ok(None),
        ProviderPageState::AccountChooser { accounts } => {
            match select_account(&accounts, grant.account.as_deref()) {
                Ok(chosen) => Ok(Some(chosen.to_owned())),
                Err(_) if accounts.is_empty() => Err(SsoAttemptOutcome::Expired {
                    reason: "no signed-in account found on identity provider".to_owned(),
                }),
                Err(_) => Err(SsoAttemptOutcome::AccountSelectionRequired { accounts }),
            }
        }
        ProviderPageState::ConsentScreen => Err(SsoAttemptOutcome::ConsentRequired {
            reason: "OAuth consent screen requires explicit user approval (auto-click is disabled)"
                .to_owned(),
            url: page_url.to_owned(),
        }),
        ProviderPageState::InteractiveChallenge { reason } => {
            Err(SsoAttemptOutcome::ConsentRequired {
                reason,
                url: page_url.to_owned(),
            })
        }
        ProviderPageState::LoginForm => Err(SsoAttemptOutcome::Expired {
            reason: "identity provider session expired".to_owned(),
        }),
    }
}

fn is_consent_screen(
    path_lower: &str,
    html_lower: &str,
    visible_lower: &str,
    dom: Option<&Dom>,
) -> bool {
    if let Some(d) = dom {
        for sel in [
            "[data-auth-screen=\"consent\"]",
            "[data-page=\"consent\"]",
            "#consent-form",
            "form[action*=\"consent\"]",
            "form[action*=\"approve\"]",
        ] {
            if css(d, d.root, sel).is_ok_and(|m| !m.is_empty()) {
                return true;
            }
        }
    }

    let consent_phrases = [
        "wants to access your",
        "requests permission",
        "requesting permission",
        "permissions requested",
        "review permissions",
        "by clicking allow",
        "grant access",
        "authorize application",
        "share your name, email",
        "will allow this app to",
        "へのアクセスを求めています",
        "へのアクセスをリクエストしています",
        "アカウントへのアクセスを許可",
        "権限の同意",
        "アクセス権を付与",
        "このアプリを許可",
        "以下の権限",
    ];
    if consent_phrases.iter().any(|p| visible_lower.contains(p)) {
        return true;
    }

    let path_is_consent = path_lower.contains("/consent")
        || path_lower.contains("/oauth2/approval")
        || path_lower.contains("/oauth/consent");
    if path_is_consent && !has_fresh_email_input(dom) {
        return true;
    }

    // Submit/action button saying Allow/Approve/Authorize combined with OAuth scope markers.
    let has_scope_marker = html_lower.contains("name=\"scope\"")
        || html_lower.contains("name='scope'")
        || html_lower.contains("data-scope")
        || visible_lower.contains("permission");
    has_scope_marker && has_consent_action_button(dom)
}

fn has_consent_action_button(dom: Option<&Dom>) -> bool {
    let Some(d) = dom else {
        return false;
    };
    let button_labels = [
        "allow",
        "approve",
        "authorize",
        "grant",
        "accept",
        "許可",
        "同意",
        "承認",
    ];
    for id in d.descendants_or_self(d.root) {
        let node = d.node(id);
        if node.kind != NodeKind::Element {
            continue;
        }
        let text = match node.tag.as_ref() {
            "button" => normalize_ws_lower(&d.text_content(id)),
            "input"
                if d.attr(id, "type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("submit")) =>
            {
                d.attr(id, "value")
                    .map(normalize_ws_lower)
                    .unwrap_or_default()
            }
            _ => continue,
        };
        if button_labels
            .iter()
            .any(|lbl| text == *lbl || text.starts_with(&format!("{lbl} ")))
        {
            return true;
        }
    }
    false
}

fn detect_interactive_challenge(
    path_lower: &str,
    html_lower: &str,
    visible_lower: &str,
    raw_html: &str,
    dom: Option<&Dom>,
) -> Option<String> {
    // CAPTCHA markers (never invoke automated solvers per #122 §3.7).
    let captcha_markers = [
        "g-recaptcha",
        "h-captcha",
        "cf-turnstile",
        "recaptcha/api",
        "hcaptcha.com",
        "data-auth-screen=\"captcha\"",
    ];
    let captcha_phrases = [
        "verify you are human",
        "i'm not a robot",
        "complete the captcha",
        "solve the captcha",
        "私はロボットではありません",
        "画像認証",
    ];
    if captcha_markers.iter().any(|m| html_lower.contains(m))
        || captcha_phrases.iter().any(|p| visible_lower.contains(p))
        || path_lower.contains("/captcha")
    {
        return Some("CAPTCHA challenge requires interactive user completion".to_owned());
    }

    // 2FA / OTP / Passkey / Security key challenges.
    if let Some(d) = dom {
        for sel in [
            "input[autocomplete=\"one-time-code\"]",
            "input[name*=\"otp\"]",
            "input[name*=\"totp\"]",
            "input[name*=\"mfa\"]",
            "input[name*=\"2fa\"]",
            "[data-auth-screen=\"challenge\"]",
            "[data-auth-screen=\"mfa\"]",
        ] {
            if css(d, d.root, sel).is_ok_and(|m| !m.is_empty()) {
                return Some(
                    "two-factor verification code requires interactive user input".to_owned(),
                );
            }
        }
    }
    let mfa_phrases = [
        "2-step verification",
        "two-step verification",
        "two-factor authentication",
        "enter the verification code",
        "enter your verification code",
        "authenticator app",
        "use your passkey",
        "insert your security key",
        "2段階認証",
        "二段階認証",
        "認証コードを入力",
        "確認コードを入力",
    ];
    if mfa_phrases.iter().any(|p| visible_lower.contains(p))
        || path_lower.contains("/challenge/totp")
        || path_lower.contains("/challenge/ipp")
        || path_lower.contains("/challenge/sk")
        || path_lower.contains("/two-factor")
        || path_lower.contains("/2fa")
        || path_lower.contains("/mfa")
    {
        return Some("two-factor or passkey challenge requires interactive user input".to_owned());
    }

    // Re-authentication password prompt (existing account identity already
    // fixed, asking to confirm password rather than a fresh login form).
    let reauth_phrases = [
        "verify it's you",
        "verify it’s you",
        "confirm your password",
        "re-enter your password",
        "reenter your password",
        "confirm it's you",
        "本人確認",
        "パスワードを再入力",
        "パスワードを確認",
    ];
    let has_pwd = has_main_password_input(raw_html);
    if has_pwd
        && (reauth_phrases.iter().any(|p| visible_lower.contains(p))
            || path_lower.contains("/challenge/pwd")
            || path_lower.contains("/reauth")
            || (!has_fresh_email_input(dom) && path_lower.contains("/challenge/")))
    {
        return Some("password re-authentication requires interactive user input".to_owned());
    }

    None
}

fn has_fresh_email_input(dom: Option<&Dom>) -> bool {
    let Some(d) = dom else {
        return false;
    };
    for id in d.descendants_or_self(d.root) {
        let node = d.node(id);
        if node.kind != NodeKind::Element || node.tag != "input" {
            continue;
        }
        let ty = d
            .attr(id, "type")
            .unwrap_or("text")
            .trim()
            .to_ascii_lowercase();
        if ty == "hidden" || ty == "password" || ty == "submit" || ty == "checkbox" || ty == "radio"
        {
            continue;
        }
        let name = d.attr(id, "name").unwrap_or("").to_ascii_lowercase();
        let autocomplete = d
            .attr(id, "autocomplete")
            .unwrap_or("")
            .to_ascii_lowercase();
        if ty == "email"
            || name.contains("email")
            || name.contains("user")
            || name.contains("login")
            || name == "identifier"
            || autocomplete == "username"
            || autocomplete == "email"
        {
            return true;
        }
    }
    false
}

fn extract_account_chooser(
    path_lower: &str,
    visible_lower: &str,
    raw_html: &str,
    dom: Option<&Dom>,
) -> Option<Vec<String>> {
    let d = dom?;
    // A page with a visible password box is a login form or re-auth challenge,
    // not an account chooser.
    if has_main_password_input(raw_html) {
        return None;
    }

    let mut accounts = Vec::new();
    let mut seen = HashSet::new();

    // Explicit provider attributes (Google's `data-identifier`, generic `data-email` / `data-account`).
    for attr in [
        "data-identifier",
        "data-email",
        "data-account-email",
        "data-account",
    ] {
        for id in d.descendants_or_self(d.root) {
            let node = d.node(id);
            if node.kind != NodeKind::Element {
                continue;
            }
            if let Some(val) = d.attr(id, attr) {
                let trimmed = val.trim();
                if trimmed.contains('@') || attr == "data-identifier" {
                    push_unique_account(&mut accounts, &mut seen, trimmed);
                }
            }
        }
    }

    let chooser_context = path_lower.contains("accountchooser")
        || path_lower.contains("selectaccount")
        || path_lower.contains("select_account")
        || path_lower.contains("choose-account")
        || visible_lower.contains("choose an account")
        || visible_lower.contains("pick an account")
        || visible_lower.contains("select an account")
        || visible_lower.contains("アカウントの選択")
        || visible_lower.contains("アカウントを選択")
        || css(
            d,
            d.root,
            "[data-auth-screen=\"account_chooser\"], #account-chooser, .account-chooser",
        )
        .is_ok_and(|m| !m.is_empty());

    if accounts.is_empty() && chooser_context {
        // Fallback: extract email-like tokens inside clickable/option nodes.
        for id in d.descendants_or_self(d.root) {
            let node = d.node(id);
            if node.kind != NodeKind::Element {
                continue;
            }
            let is_item = matches!(node.tag.as_ref(), "a" | "button" | "li")
                || d.attr(id, "role")
                    .is_some_and(|r| matches!(r, "option" | "listitem" | "button" | "link"));
            if !is_item {
                continue;
            }
            for token in d.text_content(id).split_whitespace() {
                let clean = token.trim_matches(|c: char| {
                    matches!(c, '(' | ')' | '<' | '>' | ',' | ';' | '"' | '\'')
                });
                if looks_like_email(clean) {
                    push_unique_account(&mut accounts, &mut seen, clean);
                }
            }
        }
    }

    if !accounts.is_empty() {
        Some(accounts)
    } else {
        None
    }
}

fn push_unique_account(accounts: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 254 {
        return;
    }
    let key = trimmed.to_ascii_lowercase();
    if seen.insert(key) {
        accounts.push(trimmed.to_owned());
    }
}

fn looks_like_email(token: &str) -> bool {
    let Some((local, domain)) = token.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>'))
}

fn element_action_target(dom: &Dom, id: NodeId) -> Option<String> {
    for attr in ["href", "data-href", "data-login-uri", "data-url"] {
        if let Some(val) = dom.attr(id, attr).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(val.to_owned());
        }
    }
    if dom.node(id).tag == "iframe" {
        if let Some(src) = dom.attr(id, "src").map(str::trim).filter(|s| !s.is_empty()) {
            return Some(src.to_owned());
        }
    }
    // Check descendant link inside a wrapper div (e.g. `div.g_id_signin > a`).
    for desc in dom.descendants_or_self(id) {
        if desc == id {
            continue;
        }
        let node = dom.node(desc);
        if node.kind == NodeKind::Element && node.tag == "a" {
            if let Some(href) = dom
                .attr(desc, "href")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(href.to_owned());
            }
        }
    }
    // Check enclosing `<form action="...">` for `<button type="submit">`.
    let mut cur = dom.parent(id);
    while let Some(ancestor) = cur {
        let node = dom.node(ancestor);
        if node.kind == NodeKind::Element && node.tag == "form" {
            if let Some(action) = dom
                .attr(ancestor, "action")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(action.to_owned());
            }
            break;
        }
        cur = dom.parent(ancestor);
    }
    None
}

fn visible_body_text(dom: &Dom) -> String {
    let mut out = String::new();
    let mut stack = vec![dom.root];
    while let Some(id) = stack.pop() {
        let node = dom.node(id);
        match node.kind {
            NodeKind::Element => {
                if matches!(
                    node.tag.as_ref(),
                    "script" | "style" | "noscript" | "template"
                ) {
                    continue;
                }
                for &child in node.children.iter().rev() {
                    stack.push(child);
                }
            }
            NodeKind::Text => {
                out.push_str(node.data.as_str());
                out.push(' ');
            }
            _ => {
                for &child in node.children.iter().rev() {
                    stack.push(child);
                }
            }
        }
    }
    out
}

fn normalize_ws_lower(input: &str) -> String {
    input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_grant(account: Option<&str>) -> AuthGrant {
        AuthGrant {
            domain: "notion.so".into(),
            session: "default".into(),
            provider: Some("google".into()),
            account: account.map(str::to_owned),
            granted_at_unix_s: 1,
            last_success_at_unix_s: None,
            earliest_cookie_expiry_unix_s: None,
        }
    }

    #[test]
    fn sso_button_candidates_preserve_playbook_then_markers_then_text_order() {
        let mut sso = BTreeMap::new();
        sso.insert("google".into(), "button#custom-google-sso".into());
        let spec = PlaybookAuthSpec {
            login_url: Some("https://www.notion.so/login".into()),
            sso,
            logged_in_check: None,
        };
        let list = sso_button_candidates(AuthProvider::Google, Some(&spec));
        assert_eq!(list[0].source, SsoCandidateSource::Playbook);
        assert_eq!(
            list[0].selector.as_deref(),
            Some("button#custom-google-sso")
        );

        let first_marker = list
            .iter()
            .position(|c| c.source == SsoCandidateSource::ProviderMarker)
            .unwrap();
        let first_text = list
            .iter()
            .position(|c| c.source == SsoCandidateSource::ButtonText)
            .unwrap();
        assert!(first_marker > 0);
        assert!(first_text > first_marker);
        assert!(list
            .iter()
            .any(|c| c.selector.as_deref() == Some("div.g_id_signin")));
        assert!(list
            .iter()
            .any(|c| c.text_hint.as_deref() == Some("Continue with Google")));
        assert!(list
            .iter()
            .any(|c| c.text_hint.as_deref() == Some("Google でログイン")));
    }

    #[test]
    fn extract_sso_action_url_prefers_playbook_over_marker_and_ja_text() {
        let html = r#"
        <html><body>
          <a href="/sso/text-google">Google でログイン</a>
          <div class="g_id_signin"><a href="/sso/marker-google">GSI</a></div>
          <a id="pb-btn" href="/sso/playbook-google">Sign in</a>
        </body></html>
        "#;
        let mut sso = BTreeMap::new();
        sso.insert("google".into(), "a#pb-btn".into());
        let spec = PlaybookAuthSpec {
            login_url: None,
            sso,
            logged_in_check: None,
        };
        assert_eq!(
            extract_sso_action_url(
                html,
                "https://www.notion.so/login",
                AuthProvider::Google,
                Some(&spec)
            )
            .as_deref(),
            Some("https://www.notion.so/sso/playbook-google")
        );
        assert_eq!(
            extract_sso_action_url(
                html,
                "https://www.notion.so/login",
                AuthProvider::Google,
                None
            )
            .as_deref(),
            Some("https://www.notion.so/sso/marker-google")
        );
        let text_only = r#"<html><body><a href="/ja-google">Google でログイン</a></body></html>"#;
        assert_eq!(
            extract_sso_action_url(
                text_only,
                "https://www.notion.so/login",
                AuthProvider::Google,
                None
            )
            .as_deref(),
            Some("https://www.notion.so/ja-google")
        );
    }

    #[test]
    fn classify_provider_page_covers_all_five_states_and_never_confuses_consent() {
        let grant = sample_grant(None);

        // 1. ReturnedToSite
        assert_eq!(
            classify_provider_page(
                "https://www.notion.so/callback?code=ok",
                "<html><body>Welcome back</body></html>",
                &grant,
            ),
            ProviderPageState::ReturnedToSite
        );

        // 2. ConsentScreen even when an email identifier is displayed on the page
        let consent_html = r#"
        <html><body>
          <div data-email="alice@example.com">alice@example.com</div>
          <h1>Notion wants to access your Google Account</h1>
          <form action="/oauth/consent/approve"><button type="submit">Allow</button></form>
        </body></html>
        "#;
        assert_eq!(
            classify_provider_page(
                "https://accounts.google.com/signin/oauth/consent",
                consent_html,
                &grant,
            ),
            ProviderPageState::ConsentScreen
        );
        assert!(matches!(
            sso_outcome_for_page(
                ProviderPageState::ConsentScreen,
                "https://accounts.google.com/signin/oauth/consent",
                &grant
            ),
            Err(SsoAttemptOutcome::ConsentRequired { .. })
        ));

        // 3. InteractiveChallenge (2FA, CAPTCHA, re-auth password)
        let otp_html = r#"<html><body><h1>2-Step Verification</h1><input autocomplete="one-time-code"></body></html>"#;
        assert!(matches!(
            classify_provider_page(
                "https://accounts.google.com/signin/v2/challenge/totp",
                otp_html,
                &grant,
            ),
            ProviderPageState::InteractiveChallenge { .. }
        ));
        let captcha_html = r#"<html><body><div class="g-recaptcha"></div></body></html>"#;
        assert!(matches!(
            classify_provider_page(
                "https://accounts.google.com/v3/signin",
                captcha_html,
                &grant,
            ),
            ProviderPageState::InteractiveChallenge { .. }
        ));
        let reauth_html = r#"<html><body><h1>Verify it's you</h1><form><input type="password" name="pwd"></form></body></html>"#;
        assert!(matches!(
            classify_provider_page(
                "https://accounts.google.com/signin/v2/challenge/pwd",
                reauth_html,
                &grant,
            ),
            ProviderPageState::InteractiveChallenge { .. }
        ));

        // 4. AccountChooser (D-063: never auto-pick multiple without --account)
        let chooser_html = r#"
        <html><body>
          <h1>Choose an account</h1>
          <ul>
            <li data-identifier="alice@example.com">Alice</li>
            <li data-identifier="bob@example.com">Bob</li>
          </ul>
        </body></html>
        "#;
        let state = classify_provider_page(
            "https://accounts.google.com/o/oauth2/auth/accountchooser",
            chooser_html,
            &grant,
        );
        assert_eq!(
            state,
            ProviderPageState::AccountChooser {
                accounts: vec!["alice@example.com".into(), "bob@example.com".into()],
            }
        );
        assert!(matches!(
            sso_outcome_for_page(state.clone(), "https://accounts.google.com/", &grant),
            Err(SsoAttemptOutcome::AccountSelectionRequired { accounts }) if accounts.len() == 2
        ));
        let grant_with_acct = sample_grant(Some("BOB@example.com"));
        assert_eq!(
            sso_outcome_for_page(state, "https://accounts.google.com/", &grant_with_acct),
            Ok(Some("bob@example.com".into()))
        );

        // 5. LoginForm (provider session expired)
        let login_html = r#"<html><body><h1>Sign in</h1><form><input type="email" name="identifier"><input type="password" name="Passwd"></form></body></html>"#;
        assert_eq!(
            classify_provider_page("https://accounts.google.com/v3/signin", login_html, &grant),
            ProviderPageState::LoginForm
        );
    }
}
