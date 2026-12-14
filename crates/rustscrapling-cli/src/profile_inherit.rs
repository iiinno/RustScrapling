//! Selective real browser profile inheritance with default-deny domain
//! allowlisting, sensitive-category exclusion, encrypted Auth Vault storage,
//! and Persona binding (#311).
//!
//! All imported cookie values are stored AEAD-encrypted inside `LocalVault`
//! (`ChaCha20-Poly1305` + PBKDF2-HMAC-SHA256, `0600` owner-only permissions).
//! Provenance metadata (profile, domain, cookie name, bound persona, source
//! browser label, imported timestamp) is indexed without secret values so
//! inventory (`list`) and individual deletion (`remove`) never expose or
//! decrypt plaintext secrets.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use rustscrapling_fetch::{LocalVault, Persona, VaultConfig};
use serde_json::{json, Value};
use url::Url;

use crate::vault::{
    domain_matches, enforce_read_only_guard_parsed, file_permissions_info, normalize_domain,
    now_unix_secs, push_json_str, read_passphrase, resolve_vault_path, structured_error,
    validate_profile_name, ResolvedVaultAuth, VAULT_PASSPHRASE_ENV,
};

const INHERIT_SCOPE_PREFIX: &str = "inherit:";

/// Substrings in domain names that unambiguously indicate sensitive categories.
const SENSITIVE_DOMAIN_SUBSTRINGS: &[&str] = &[
    "stripe",
    "paypal",
    "braintree",
    "checkout",
    "billing",
    "banking",
    "oauth",
    "auth0",
    "keycloak",
];

/// Unambiguous sensitive cookie-name substrings (lowercased).
const SENSITIVE_COOKIE_SUBSTRINGS: &[&str] = &[
    "id_token",
    "refresh_token",
    "access_token",
    "auth_token",
    "oauth",
    "stripe",
    "paypal",
    "checkout",
    "billing",
    "payment",
    "passwd",
    "password",
    "private_key",
    "webauthn",
    "credit_card",
    "card_number",
];

/// Domain tokens that indicate payment, billing, banking, checkout, auth,
/// OAuth, or SSO surfaces excluded by default unless `--include-sensitive`.
#[inline]
fn is_sensitive_domain_token(tok: &str) -> bool {
    matches!(
        tok,
        "stripe"
            | "paypal"
            | "braintree"
            | "adyen"
            | "square"
            | "checkout"
            | "billing"
            | "payment"
            | "payments"
            | "pay"
            | "bank"
            | "banking"
            | "wallet"
            | "card"
            | "cards"
            | "invoice"
            | "invoices"
            | "auth"
            | "oauth"
            | "oauth2"
            | "sso"
            | "idp"
            | "login"
            | "signin"
            | "signup"
            | "accounts"
            | "account"
            | "identity"
            | "okta"
            | "auth0"
            | "cognito"
            | "keycloak"
    )
}

/// Sensitive cookie-name tokens split on `_`, `-`, `.` (lowercased).
#[inline]
fn is_sensitive_cookie_token(tok: &str) -> bool {
    matches!(
        tok,
        "sso"
            | "saml"
            | "oidc"
            | "jwt"
            | "auth"
            | "bank"
            | "banking"
            | "card"
            | "cvv"
            | "secret"
            | "mfa"
            | "totp"
            | "2fa"
            | "otp"
    )
}

#[derive(Subcommand)]
pub enum InheritAction {
    /// Selectively import cookies from a browser export into the encrypted vault.
    ///
    /// Default-deny: without `--allow-domain`, 0 cookies are imported.
    /// Payment, billing, banking, checkout, auth, OAuth, and SSO domains/cookies
    /// are excluded by default unless `--include-sensitive` is explicitly passed.
    Import {
        /// Unique profile name for the inherited cookies.
        #[arg(long)]
        profile: String,
        /// Path to exported browser cookie/profile data (Netscape cookies.txt, JSON cookie array, or Chrome/Firefox profile JSON fixture). Omit or pass `-` to read from stdin.
        #[arg(long)]
        from: Option<PathBuf>,
        /// Allowed domain(s) to import (repeatable and comma-separated; required to import anything — default-deny imports 0).
        #[arg(long = "allow-domain", value_delimiter = ',')]
        allow_domains: Vec<String>,
        /// Optional Persona preset name (e.g. `chrome_mac_ja`) or JSON file path to bind to this inherited profile.
        #[arg(long)]
        persona: Option<String>,
        /// Explicitly opt in to importing sensitive payment/billing/auth/banking/checkout/OAuth/SSO cookies.
        #[arg(long)]
        include_sensitive: bool,
        /// Optional source browser label override (e.g. `chrome`, `firefox`, `safari`, `edge`).
        #[arg(long)]
        browser: Option<String>,
        /// Encrypted vault file path (defaults to RUSTSCRAPLING_VAULT_PATH or rustscrapling_vault.json).
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Optional secret-free JSONL audit log path.
        #[arg(long)]
        audit_log: Option<PathBuf>,
        /// Read the vault passphrase from this file instead of RUSTSCRAPLING_VAULT_PASSPHRASE.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
    },
    /// List inherited real-profile inventory (domains, cookie names, persona binding, timestamps — zero plaintext values).
    List {
        /// Optional profile name filter.
        #[arg(long)]
        profile: Option<String>,
        /// Optional domain filter.
        #[arg(long)]
        domain: Option<String>,
        /// Encrypted vault file path (defaults to RUSTSCRAPLING_VAULT_PATH or rustscrapling_vault.json).
        #[arg(long)]
        vault: Option<PathBuf>,
    },
    /// Remove inherited cookies individually by domain and/or cookie name (or an entire inherited profile).
    #[command(alias = "rm")]
    Remove {
        /// Inherited profile name to remove items from.
        #[arg(long)]
        profile: String,
        /// Optional domain filter (removes only cookies matching this domain).
        #[arg(long)]
        domain: Option<String>,
        /// Optional cookie name filter (removes only cookies matching this name).
        #[arg(long)]
        cookie: Option<String>,
        /// Encrypted vault file path (defaults to RUSTSCRAPLING_VAULT_PATH or rustscrapling_vault.json).
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Optional secret-free JSONL audit log path.
        #[arg(long)]
        audit_log: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedCookie {
    pub domain: String,
    pub name: String,
    pub value: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub expires_at_unix: Option<u64>,
    pub same_site: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBrowserExport {
    pub source_browser: String,
    pub cookies: Vec<ExportedCookie>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InheritScopeMeta {
    pub profile: String,
    pub domain: String,
    pub persona: Option<String>,
    pub source_browser: String,
    pub imported_at_unix: u64,
}

fn validate_inherit_field(label: &str, value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if trimmed.contains('|') || trimmed.contains("::") || trimmed.chars().any(char::is_control) {
        return Err(format!(
            "{label} cannot contain `|`, `::`, or control characters"
        ));
    }
    Ok(trimmed.to_owned())
}

fn sanitize_browser_label(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn normalize_cookie_domain(raw: &str) -> Result<String, String> {
    let trimmed = raw
        .trim()
        .trim_start_matches("#HttpOnly_")
        .trim_start_matches('.');
    normalize_domain(trimmed)
}

fn encode_inherit_scope_parts(
    profile: &str,
    domain: &str,
    persona: Option<&str>,
    source_browser: &str,
    imported_at_unix: u64,
) -> String {
    let persona_seg = persona.unwrap_or("");
    let mut out = String::with_capacity(
        INHERIT_SCOPE_PREFIX.len()
            + profile.len()
            + domain.len()
            + persona_seg.len()
            + source_browser.len()
            + 24,
    );
    out.push_str(INHERIT_SCOPE_PREFIX);
    out.push_str(profile);
    out.push('|');
    out.push_str(domain);
    out.push('|');
    out.push_str(persona_seg);
    out.push('|');
    out.push_str(source_browser);
    out.push('|');
    let _ = write!(out, "{imported_at_unix}");
    out
}

#[allow(dead_code)]
fn encode_inherit_scope(meta: &InheritScopeMeta) -> String {
    encode_inherit_scope_parts(
        &meta.profile,
        &meta.domain,
        meta.persona.as_deref(),
        &meta.source_browser,
        meta.imported_at_unix,
    )
}

#[derive(Debug, Clone, Copy)]
struct InheritScopeRef<'a> {
    profile: &'a str,
    domain: &'a str,
    persona: Option<&'a str>,
    source_browser: &'a str,
    imported_at_unix: u64,
}

#[inline]
fn decode_inherit_scope_ref(scope: &str) -> Option<InheritScopeRef<'_>> {
    let rest = scope.strip_prefix(INHERIT_SCOPE_PREFIX)?;
    let mut it = rest.split('|');
    let profile = it.next()?;
    let domain = it.next()?;
    let persona_raw = it.next()?;
    let source_browser = it.next()?;
    let ts_raw = it.next()?;
    if it.next().is_some() {
        return None;
    }
    let imported_at_unix = ts_raw.parse::<u64>().ok()?;
    let persona = (!persona_raw.is_empty()).then_some(persona_raw);
    Some(InheritScopeRef {
        profile,
        domain,
        persona,
        source_browser,
        imported_at_unix,
    })
}

#[allow(dead_code)]
pub fn decode_inherit_scope(scope: &str) -> Option<InheritScopeMeta> {
    let r = decode_inherit_scope_ref(scope)?;
    Some(InheritScopeMeta {
        profile: r.profile.to_owned(),
        domain: r.domain.to_owned(),
        persona: r.persona.map(str::to_owned),
        source_browser: r.source_browser.to_owned(),
        imported_at_unix: r.imported_at_unix,
    })
}

#[inline]
fn is_sensitive_domain_lower(domain_lower: &str) -> bool {
    if SENSITIVE_DOMAIN_SUBSTRINGS
        .iter()
        .any(|needle| domain_lower.contains(needle))
    {
        return true;
    }
    domain_lower
        .split(['.', '-', '_'])
        .any(|tok| !tok.is_empty() && is_sensitive_domain_token(tok))
}

#[inline]
fn is_sensitive_cookie_lower(name_lower: &str) -> bool {
    if SENSITIVE_COOKIE_SUBSTRINGS
        .iter()
        .any(|needle| name_lower.contains(needle))
    {
        return true;
    }
    name_lower
        .split(['_', '-', '.'])
        .any(|tok| !tok.is_empty() && is_sensitive_cookie_token(tok))
}

#[inline]
fn with_ascii_lower<F: FnOnce(&str) -> bool>(input: &str, f: F) -> bool {
    if !input.bytes().any(|b| b.is_ascii_uppercase()) {
        return f(input);
    }
    if input.len() <= 256 {
        let mut buf = [0u8; 256];
        for (dst, &src) in buf[..input.len()].iter_mut().zip(input.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        // Lowercasing ASCII bytes preserves valid UTF-8 byte boundaries.
        let lowered = std::str::from_utf8(&buf[..input.len()]).unwrap_or(input);
        return f(lowered);
    }
    let lowered = input.to_ascii_lowercase();
    f(&lowered)
}

/// Classify whether a cookie belongs to a sensitive category (payment, billing,
/// banking, checkout, auth, OAuth, SSO) that is excluded by default.
pub fn classify_sensitive(domain: &str, cookie_name: &str) -> Option<&'static str> {
    let domain_trimmed = domain.trim().trim_start_matches('.');
    if with_ascii_lower(domain_trimmed, is_sensitive_domain_lower) {
        return Some("sensitive_domain");
    }
    let name_trimmed = cookie_name.trim();
    if with_ascii_lower(name_trimmed, is_sensitive_cookie_lower) {
        return Some("sensitive_cookie_name");
    }
    None
}

fn parse_expiry_value(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    if let Some(u) = v.as_u64() {
        return (u > 0).then_some(u);
    }
    if let Some(i) = v.as_i64() {
        return (i > 0).then_some(i as u64);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 {
            return Some(f.floor() as u64);
        }
    }
    if let Some(s) = v.as_str() {
        if let Ok(u) = s.trim().parse::<u64>() {
            return (u > 0).then_some(u);
        }
    }
    None
}

fn parse_json_cookie(item: &Value, index: usize) -> Result<ExportedCookie, String> {
    let obj = item
        .as_object()
        .ok_or_else(|| format!("cookie entry #{index} must be a JSON object"))?;
    let raw_domain = obj
        .get("domain")
        .or_else(|| obj.get("host"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("cookie entry #{index} is missing 'domain'"))?;
    let domain = normalize_cookie_domain(raw_domain)?;
    let name_raw = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("cookie entry #{index} is missing a non-empty 'name'"))?;
    if name_raw.chars().any(char::is_control) {
        return Err(format!(
            "cookie entry #{index} has invalid control characters in name"
        ));
    }
    let name = name_raw.to_owned();
    let value = obj
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("cookie entry #{index} ('{name}') is missing string 'value'"))?
        .to_owned();
    let path = obj
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_owned();
    let secure = obj.get("secure").and_then(Value::as_bool).unwrap_or(false);
    let http_only = obj
        .get("httpOnly")
        .or_else(|| obj.get("http_only"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expires_at_unix = parse_expiry_value(
        obj.get("expirationDate")
            .or_else(|| obj.get("expires"))
            .or_else(|| obj.get("expiry"))
            .or_else(|| obj.get("expires_at_unix")),
    );
    let same_site = obj
        .get("sameSite")
        .or_else(|| obj.get("same_site"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(ExportedCookie {
        domain,
        name,
        value,
        path,
        secure,
        http_only,
        expires_at_unix,
        same_site,
    })
}

fn parse_netscape_cookies(raw: &str) -> Result<ParsedBrowserExport, String> {
    let mut cookies = Vec::with_capacity((raw.len() / 80).clamp(16, 4096));
    for (line_idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (http_only, body) = if let Some(stripped) = trimmed.strip_prefix("#HttpOnly_") {
            (true, stripped)
        } else if trimmed.starts_with('#') {
            continue;
        } else {
            (false, trimmed)
        };
        let mut fields = body.splitn(7, '\t');
        let (
            Some(f_domain),
            Some(_f_flag),
            Some(f_path),
            Some(f_secure),
            Some(f_expires),
            Some(f_name),
            Some(f_value),
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
            let count = body.splitn(7, '\t').count();
            return Err(format!(
                "invalid Netscape cookies.txt line {}: expected 7 tab-separated fields, got {}",
                line_idx + 1,
                count
            ));
        };
        let domain = normalize_cookie_domain(f_domain)?;
        let path_trimmed = f_path.trim();
        let path = if path_trimmed.is_empty() {
            "/".to_owned()
        } else {
            path_trimmed.to_owned()
        };
        let secure = f_secure.trim().eq_ignore_ascii_case("true");
        let expires_at_unix = f_expires.trim().parse::<u64>().ok().filter(|&v| v > 0);
        let name_trimmed = f_name.trim();
        if name_trimmed.is_empty() || name_trimmed.chars().any(char::is_control) {
            return Err(format!(
                "invalid cookie name on Netscape cookies.txt line {}",
                line_idx + 1
            ));
        }
        cookies.push(ExportedCookie {
            domain,
            name: name_trimmed.to_owned(),
            value: f_value.to_owned(),
            path,
            secure,
            http_only,
            expires_at_unix,
            same_site: None,
        });
    }
    Ok(ParsedBrowserExport {
        source_browser: "netscape".to_owned(),
        cookies,
    })
}

/// Parse exported browser cookie/profile data in Netscape `cookies.txt`, JSON
/// cookie array, or Chrome/Firefox profile JSON fixture format.
pub fn parse_browser_export(raw: &str) -> Result<ParsedBrowserExport, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("browser export input is empty".into());
    }
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("parsing browser export JSON: {e}"))?;
        match val {
            Value::Array(items) => {
                let mut cookies = Vec::with_capacity(items.len());
                for (idx, item) in items.iter().enumerate() {
                    cookies.push(parse_json_cookie(item, idx)?);
                }
                Ok(ParsedBrowserExport {
                    source_browser: "json-export".to_owned(),
                    cookies,
                })
            }
            Value::Object(map) => {
                let browser_raw = map
                    .get("browser")
                    .or_else(|| map.get("source_browser"))
                    .or_else(|| map.get("browser_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("profile-json");
                let items = map
                    .get("cookies")
                    .or_else(|| map.get("entries"))
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        "profile JSON fixture must contain a 'cookies' array".to_string()
                    })?;
                let mut cookies = Vec::with_capacity(items.len());
                for (idx, item) in items.iter().enumerate() {
                    cookies.push(parse_json_cookie(item, idx)?);
                }
                Ok(ParsedBrowserExport {
                    source_browser: sanitize_browser_label(browser_raw),
                    cookies,
                })
            }
            _ => Err("browser export JSON must be an array or profile object".into()),
        }
    } else {
        parse_netscape_cookies(raw)
    }
}

fn read_export_input(from: Option<&Path>, no_input: bool) -> Result<String, String> {
    match from {
        Some(path) if path != Path::new("-") => {
            let file = std::fs::File::open(path)
                .map_err(|e| format!("reading browser export file {}: {e}", path.display()))?;
            let cap = file
                .metadata()
                .ok()
                .map(|m| m.len().min(64 * 1024 * 1024) as usize)
                .unwrap_or(0);
            let mut reader = BufReader::new(file);
            let mut raw = String::with_capacity(cap);
            reader
                .read_to_string(&mut raw)
                .map_err(|e| format!("reading browser export file {}: {e}", path.display()))?;
            Ok(raw)
        }
        _ => {
            crate::batch_explain::guard_no_input_stdin(
                no_input,
                false,
                "vault inherit import",
                "Pass --from <PATH> or pipe exported cookie/profile data on stdin",
            )?;
            let mut raw = String::new();
            std::io::stdin()
                .read_to_string(&mut raw)
                .map_err(|e| format!("reading browser export from stdin: {e}"))?;
            Ok(raw)
        }
    }
}

fn validate_persona_binding(spec: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = spec else {
        return Ok(None);
    };
    let persona = Persona::load(raw).map_err(|e| {
        format!(
            "invalid --persona '{raw}': {e} (run `rscr persona list` for built-in presets or pass a valid persona JSON file)"
        )
    })?;
    let id = validate_inherit_field("persona id", &persona.id)?;
    Ok(Some(id))
}

fn build_encrypted_cookie_payload(
    profile: &str,
    cookie: &ExportedCookie,
    persona: Option<&str>,
    source_browser: &str,
    imported_at_unix: u64,
) -> Result<String, String> {
    let cap = 192
        + profile.len()
        + cookie.domain.len()
        + cookie.name.len()
        + cookie.value.len()
        + cookie.path.len()
        + persona.map_or(0, |p| p.len() + 14)
        + cookie.same_site.as_ref().map_or(0, |s| s.len() + 16)
        + source_browser.len();
    let mut out = String::with_capacity(cap);
    out.push_str("{\"domain\":");
    push_json_str(&mut out, &cookie.domain);
    if let Some(exp) = cookie.expires_at_unix {
        out.push_str(",\"expires_at_unix\":");
        let _ = write!(out, "{exp}");
    }
    out.push_str(",\"http_only\":");
    out.push_str(if cookie.http_only { "true" } else { "false" });
    out.push_str(",\"imported_at_unix\":");
    let _ = write!(out, "{imported_at_unix}");
    out.push_str(",\"name\":");
    push_json_str(&mut out, &cookie.name);
    out.push_str(",\"path\":");
    push_json_str(&mut out, &cookie.path);
    if let Some(p) = persona {
        out.push_str(",\"persona\":");
        push_json_str(&mut out, p);
    }
    out.push_str(",\"profile\":");
    push_json_str(&mut out, profile);
    if let Some(ref ss) = cookie.same_site {
        out.push_str(",\"same_site\":");
        push_json_str(&mut out, ss);
    }
    out.push_str(",\"secure\":");
    out.push_str(if cookie.secure { "true" } else { "false" });
    out.push_str(",\"source_browser\":");
    push_json_str(&mut out, source_browser);
    out.push_str(",\"value\":");
    push_json_str(&mut out, &cookie.value);
    out.push_str(",\"version\":1}");
    Ok(out)
}

/// Assemble an HTTP `Cookie:` header value in a single pre-sized allocation.
pub(crate) fn format_cookie_header(pairs: &[(String, String)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let total_len: usize = pairs
        .iter()
        .map(|(k, v)| k.len() + 1 + v.len())
        .sum::<usize>()
        + (pairs.len() - 1) * 2;
    let mut out = String::with_capacity(total_len);
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push_str("; ");
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
    }
    out
}

fn cookie_path_matches(request_path: &str, cookie_path: &str) -> bool {
    let cp = cookie_path.trim();
    if cp.is_empty() || cp == "/" {
        return true;
    }
    let rp = if request_path.is_empty() {
        "/"
    } else {
        request_path
    };
    if rp == cp {
        return true;
    }
    if !rp.starts_with(cp) {
        return false;
    }
    cp.ends_with('/') || rp.as_bytes().get(cp.len()) == Some(&b'/')
}

/// Resolve and decrypt an inherited real-browser profile for an outgoing
/// `--vault-profile` request, enforcing Read-Only and domain-boundary guards
/// before decrypting any cookie values and propagating any bound Persona.
pub(crate) fn resolve_inherited_profile_for_request(
    profile: &str,
    vault: &LocalVault,
    keys: &[(String, String)],
    method: &str,
    target_url: &str,
    parsed_url: &Url,
    has_request_body: bool,
) -> Result<Option<ResolvedVaultAuth>, String> {
    let target_host = parsed_url.host_str().unwrap_or("");
    let mut first_profile_domain: Option<&str> = None;
    let mut matching_entries: Vec<(&str, &str, InheritScopeRef<'_>)> = Vec::new();
    for (scope, cookie_name) in keys {
        let Some(meta) = decode_inherit_scope_ref(scope) else {
            continue;
        };
        if meta.profile != profile {
            continue;
        }
        if first_profile_domain.is_none() {
            first_profile_domain = Some(meta.domain);
        }
        if domain_matches(target_host, meta.domain) {
            matching_entries.push((scope.as_str(), cookie_name.as_str(), meta));
        }
    }
    let Some(first_domain) = first_profile_domain else {
        return Ok(None);
    };

    let guard_domain = matching_entries
        .first()
        .map(|(_, _, meta)| meta.domain.to_owned())
        .unwrap_or_else(|| first_domain.to_owned());

    // Enforce physical Read-Only & Domain Boundary guards BEFORE decrypting secrets.
    enforce_read_only_guard_parsed(
        method,
        parsed_url,
        target_url,
        has_request_body,
        &guard_domain,
        profile,
        true,
    )?;

    let passphrase = std::env::var(VAULT_PASSPHRASE_ENV).map_err(|_| {
        structured_error(
            "auth_required",
            &format!(
                "Vault passphrase is required in {VAULT_PASSPHRASE_ENV} to unlock inherited profile '{profile}'"
            ),
            &format!("Export {VAULT_PASSPHRASE_ENV} before running with --vault-profile"),
        )
    })?;

    let now = now_unix_secs();
    let is_https = parsed_url.scheme().eq_ignore_ascii_case("https");
    let req_path = parsed_url.path();
    let mut cookie_pairs: Vec<(String, String)> = Vec::with_capacity(matching_entries.len());
    let mut secrets: Vec<String> = Vec::with_capacity(matching_entries.len() + 1);
    let mut bound_persona: Option<String> = None;
    let mut expired_count: usize = 0;

    for (scope, cookie_name, meta) in matching_entries {
        if bound_persona.is_none() {
            if let Some(p) = meta.persona {
                bound_persona = Some(p.to_owned());
            }
        }
        let raw_payload = vault
            .get_secret(passphrase.as_bytes(), scope, cookie_name, Some(target_host))
            .map_err(|e| {
                structured_error(
                    "auth_required",
                    &format!("Failed to unlock inherited profile '{profile}': {e}"),
                    &format!("Verify {VAULT_PASSPHRASE_ENV} matches the vault passphrase"),
                )
            })?
            .ok_or_else(|| {
                structured_error(
                    "auth_required",
                    &format!(
                        "Inherited cookie '{cookie_name}' in profile '{profile}' no longer exists"
                    ),
                    &format!(
                        "Re-import with `rscr vault inherit import --profile {profile} --allow-domain {guard_domain}`"
                    ),
                )
            })?;

        let val: Value = serde_json::from_str(&raw_payload).map_err(|_| {
            structured_error(
                "auth_required",
                &format!(
                    "Inherited profile '{profile}' cookie '{cookie_name}' has a malformed encrypted payload"
                ),
                &format!(
                    "Re-import with `rscr vault inherit import --profile {profile} --allow-domain {guard_domain}`"
                ),
            )
        })?;

        let payload_domain = val
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or(meta.domain);
        enforce_read_only_guard_parsed(
            method,
            parsed_url,
            target_url,
            has_request_body,
            payload_domain,
            profile,
            true,
        )?;

        if bound_persona.is_none() {
            bound_persona = val
                .get("persona")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }

        if let Some(exp) = val.get("expires_at_unix").and_then(Value::as_u64) {
            if now >= exp {
                expired_count += 1;
                continue;
            }
        }

        let secure = val.get("secure").and_then(Value::as_bool).unwrap_or(false);
        if secure && !is_https {
            continue;
        }

        let cookie_path = val.get("path").and_then(Value::as_str).unwrap_or("/");
        if !cookie_path_matches(req_path, cookie_path) {
            continue;
        }

        let name = val
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(cookie_name)
            .to_owned();
        let value = val
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if value.len() >= 4 {
            secrets.push(value.clone());
        }
        cookie_pairs.push((name, value));
    }

    if cookie_pairs.is_empty() && expired_count > 0 {
        return Err(structured_error(
            "auth_required",
            &format!(
                "All inherited cookies for profile '{profile}' (domain '{guard_domain}') have expired"
            ),
            &format!(
                "Re-import fresh cookies with `rscr vault inherit import --profile {profile} --allow-domain {guard_domain}`"
            ),
        ));
    }

    let mut headers = Vec::new();
    if !cookie_pairs.is_empty() {
        let cookie_header = format_cookie_header(&cookie_pairs);
        if cookie_header.len() >= 4 {
            secrets.push(cookie_header.clone());
        }
        headers.push(("Cookie".to_owned(), cookie_header));
    }

    Ok(Some(ResolvedVaultAuth::from_inherited(
        profile.to_owned(),
        guard_domain,
        headers,
        secrets,
        bound_persona,
    )))
}

pub fn run(action: InheritAction, no_input: bool) -> Result<(), String> {
    match action {
        InheritAction::Import {
            profile,
            from,
            allow_domains,
            persona,
            include_sensitive,
            browser,
            vault,
            audit_log,
            passphrase_file,
        } => {
            let profile = validate_profile_name(&profile)?;
            let profile = validate_inherit_field("vault profile name", &profile)?;
            let bound_persona = validate_persona_binding(persona.as_deref())?;

            let mut normalized_allowed: Vec<String> = Vec::new();
            for raw_domain in allow_domains {
                let trimmed = raw_domain.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let dom = normalize_cookie_domain(trimmed)?;
                if !normalized_allowed.contains(&dom) {
                    normalized_allowed.push(dom);
                }
            }

            let raw_input = read_export_input(from.as_deref(), no_input)?;
            let parsed = parse_browser_export(&raw_input)?;
            let source_browser = browser
                .as_deref()
                .map(sanitize_browser_label)
                .unwrap_or(parsed.source_browser);

            // Strict Default-Deny: without at least one --allow-domain, import 0 cookies
            // and do not create or modify the vault file.
            if normalized_allowed.is_empty() {
                println!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "status": "default_deny",
                        "profile": profile,
                        "persona": bound_persona,
                        "source_browser": source_browser,
                        "imported_count": 0,
                        "skipped_domain_count": parsed.cookies.len(),
                        "skipped_sensitive_count": 0,
                        "domains": [],
                        "items": [],
                        "skipped_sensitive": [],
                        "reason": "Default-deny: no --allow-domain specified; 0 cookies imported",
                    })
                );
                return Ok(());
            }

            let mut selected: Vec<ExportedCookie> = Vec::new();
            let mut skipped_domain_count: usize = 0;
            let mut skipped_sensitive: Vec<Value> = Vec::new();

            for cookie in parsed.cookies {
                let allowed = normalized_allowed
                    .iter()
                    .any(|allowed_domain| domain_matches(&cookie.domain, allowed_domain));
                if !allowed {
                    skipped_domain_count += 1;
                    continue;
                }
                if let Some(reason) = classify_sensitive(&cookie.domain, &cookie.name) {
                    if !include_sensitive {
                        skipped_sensitive.push(json!({
                            "domain": cookie.domain,
                            "cookie_name": cookie.name,
                            "reason": reason,
                        }));
                        continue;
                    }
                }
                selected.push(cookie);
            }

            let path = resolve_vault_path(vault.as_deref());
            if selected.is_empty() {
                let (permissions_octal, owner_only) = file_permissions_info(&path);
                println!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "status": "empty",
                        "profile": profile,
                        "persona": bound_persona,
                        "source_browser": source_browser,
                        "include_sensitive": include_sensitive,
                        "imported_count": 0,
                        "skipped_domain_count": skipped_domain_count,
                        "skipped_sensitive_count": skipped_sensitive.len(),
                        "domains": [],
                        "items": [],
                        "skipped_sensitive": skipped_sensitive,
                        "vault_path": path.to_string_lossy(),
                        "permissions_octal": permissions_octal,
                        "owner_only": owner_only,
                    })
                );
                return Ok(());
            }

            let pass = read_passphrase(passphrase_file.as_deref())?;
            let v = LocalVault::new(VaultConfig {
                vault_path: path.clone(),
                audit_log_path: audit_log,
            });
            let existing_keys = v.list_keys()?;
            let now = now_unix_secs();

            // Pre-index existing inherited keys for this profile by (domain, cookie_name)
            // so re-import deduplication runs in O(N + M) instead of O(N * M).
            let mut existing_by_domain_name: HashMap<(&str, &str), Vec<&str>> =
                HashMap::with_capacity(existing_keys.len());
            for (existing_scope, existing_key_id) in &existing_keys {
                if let Some(meta) = decode_inherit_scope_ref(existing_scope) {
                    if meta.profile == profile {
                        existing_by_domain_name
                            .entry((meta.domain, existing_key_id.as_str()))
                            .or_default()
                            .push(existing_scope.as_str());
                    }
                }
            }

            let mut imported_domains = BTreeSet::new();
            let mut imported_items = Vec::with_capacity(selected.len());

            for cookie in &selected {
                // Remove any prior inherited entry for the same (profile, domain, cookie_name)
                // so re-imports update cleanly without stale duplicates.
                if let Some(stale_scopes) =
                    existing_by_domain_name.remove(&(cookie.domain.as_str(), cookie.name.as_str()))
                {
                    for existing_scope in stale_scopes {
                        let _ = v.delete_secret(existing_scope, &cookie.name)?;
                    }
                }

                let scope = encode_inherit_scope_parts(
                    &profile,
                    &cookie.domain,
                    bound_persona.as_deref(),
                    &source_browser,
                    now,
                );
                let payload = build_encrypted_cookie_payload(
                    &profile,
                    cookie,
                    bound_persona.as_deref(),
                    &source_browser,
                    now,
                )?;
                v.set_secret(pass.as_bytes(), &scope, &cookie.name, &payload)?;

                imported_domains.insert(cookie.domain.clone());
                imported_items.push(json!({
                    "profile": profile,
                    "domain": cookie.domain,
                    "cookie_name": cookie.name,
                    "persona": bound_persona,
                    "source_browser": source_browser,
                    "imported_at_unix": now,
                }));
            }

            let (permissions_octal, owner_only) = file_permissions_info(&path);
            let domains_vec: Vec<String> = imported_domains.into_iter().collect();
            println!(
                "{}",
                json!({
                    "schema_version": 1,
                    "status": "imported",
                    "profile": profile,
                    "persona": bound_persona,
                    "source_browser": source_browser,
                    "include_sensitive": include_sensitive,
                    "imported_count": imported_items.len(),
                    "skipped_domain_count": skipped_domain_count,
                    "skipped_sensitive_count": skipped_sensitive.len(),
                    "domains": domains_vec,
                    "items": imported_items,
                    "skipped_sensitive": skipped_sensitive,
                    "vault_path": path.to_string_lossy(),
                    "permissions_octal": permissions_octal,
                    "owner_only": owner_only,
                })
            );
            Ok(())
        }
        InheritAction::List {
            profile,
            domain,
            vault,
        } => {
            let domain_filter = domain.as_deref().map(normalize_cookie_domain).transpose()?;
            let path = resolve_vault_path(vault.as_deref());
            let exists = path.exists();
            let (permissions_octal, owner_only) = file_permissions_info(&path);
            let v = LocalVault::new(VaultConfig::new(&path));
            let keys = if exists { v.list_keys()? } else { Vec::new() };

            let mut profiles_set = BTreeSet::new();
            let mut domains_set = BTreeSet::new();
            let mut items = Vec::new();

            for (scope, cookie_name) in keys {
                let Some(meta) = decode_inherit_scope_ref(&scope) else {
                    continue;
                };
                if let Some(ref p_filter) = profile {
                    if meta.profile != p_filter {
                        continue;
                    }
                }
                if let Some(ref d_filter) = domain_filter {
                    if !domain_matches(meta.domain, d_filter) && meta.domain != d_filter {
                        continue;
                    }
                }
                profiles_set.insert(meta.profile.to_owned());
                domains_set.insert(meta.domain.to_owned());
                items.push(json!({
                    "profile": meta.profile,
                    "domain": meta.domain,
                    "cookie_name": cookie_name,
                    "persona": meta.persona,
                    "source_browser": meta.source_browser,
                    "imported_at_unix": meta.imported_at_unix,
                }));
            }

            println!(
                "{}",
                json!({
                    "schema_version": 1,
                    "vault_path": path.to_string_lossy(),
                    "exists": exists,
                    "permissions_octal": permissions_octal,
                    "owner_only": owner_only,
                    "count": items.len(),
                    "profiles": profiles_set.into_iter().collect::<Vec<_>>(),
                    "domains": domains_set.into_iter().collect::<Vec<_>>(),
                    "items": items,
                })
            );
            Ok(())
        }
        InheritAction::Remove {
            profile,
            domain,
            cookie,
            vault,
            audit_log,
        } => {
            let profile = validate_profile_name(&profile)?;
            let domain_filter = domain.as_deref().map(normalize_cookie_domain).transpose()?;
            let path = resolve_vault_path(vault.as_deref());
            let v = LocalVault::new(VaultConfig {
                vault_path: path.clone(),
                audit_log_path: audit_log,
            });
            let keys = if path.exists() {
                v.list_keys()?
            } else {
                Vec::new()
            };

            let mut targets: Vec<(String, String, String)> = Vec::new();
            for (scope, cookie_name) in keys {
                let domain_owned = {
                    let Some(meta) = decode_inherit_scope_ref(&scope) else {
                        continue;
                    };
                    if meta.profile != profile {
                        continue;
                    }
                    if let Some(ref d_filter) = domain_filter {
                        if meta.domain != d_filter && !domain_matches(meta.domain, d_filter) {
                            continue;
                        }
                    }
                    if let Some(ref c_filter) = cookie {
                        if &cookie_name != c_filter {
                            continue;
                        }
                    }
                    meta.domain.to_owned()
                };
                targets.push((scope, cookie_name, domain_owned));
            }

            let mut removed_items = Vec::new();
            for (scope, cookie_name, item_domain) in targets {
                if v.delete_secret(&scope, &cookie_name)? {
                    removed_items.push(json!({
                        "domain": item_domain,
                        "cookie_name": cookie_name,
                    }));
                }
            }

            println!(
                "{}",
                json!({
                    "schema_version": 1,
                    "removed": !removed_items.is_empty(),
                    "removed_count": removed_items.len(),
                    "profile": profile,
                    "removed_items": removed_items,
                })
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_netscape_json_array_and_profile_fixture_formats() {
        let netscape = "\
# Netscape HTTP Cookie File
.docs.example.com\tTRUE\t/\tTRUE\t1900000000\ttheme\tdark-secret-1
#HttpOnly_news.example.org\tFALSE\t/app\tTRUE\t0\tsession_pref\tval-secret-2
";
        let parsed = parse_browser_export(netscape).unwrap();
        assert_eq!(parsed.source_browser, "netscape");
        assert_eq!(parsed.cookies.len(), 2);
        assert_eq!(parsed.cookies[0].domain, "docs.example.com");
        assert_eq!(parsed.cookies[0].name, "theme");
        assert!(!parsed.cookies[0].http_only);
        assert!(parsed.cookies[0].secure);
        assert_eq!(parsed.cookies[1].domain, "news.example.org");
        assert!(parsed.cookies[1].http_only);
        assert_eq!(parsed.cookies[1].expires_at_unix, None);

        let json_arr = r#"[
            {"domain": ".blog.example.com", "name": "lang", "value": "ja", "secure": true, "httpOnly": false, "expirationDate": 1900000000.5}
        ]"#;
        let parsed_arr = parse_browser_export(json_arr).unwrap();
        assert_eq!(parsed_arr.source_browser, "json-export");
        assert_eq!(parsed_arr.cookies[0].domain, "blog.example.com");
        assert_eq!(parsed_arr.cookies[0].expires_at_unix, Some(1900000000));

        let fixture = r#"{
            "browser": "Chrome",
            "cookies": [
                {"host": ".docs.example.com", "name": "pref", "value": "compact"}
            ]
        }"#;
        let parsed_fix = parse_browser_export(fixture).unwrap();
        assert_eq!(parsed_fix.source_browser, "chrome");
        assert_eq!(parsed_fix.cookies[0].domain, "docs.example.com");
    }

    #[test]
    fn sensitive_classifier_excludes_payment_billing_banking_auth_oauth_sso() {
        assert_eq!(
            classify_sensitive("checkout.stripe.com", "cid"),
            Some("sensitive_domain")
        );
        assert_eq!(
            classify_sensitive("www.paypal.com", "lang"),
            Some("sensitive_domain")
        );
        assert_eq!(
            classify_sensitive("billing.example.com", "view"),
            Some("sensitive_domain")
        );
        assert_eq!(
            classify_sensitive("my-bank.example.jp", "locale"),
            Some("sensitive_domain")
        );
        assert_eq!(
            classify_sensitive("sso.corp.example.com", "pref"),
            Some("sensitive_domain")
        );
        assert_eq!(
            classify_sensitive("oauth.example.com", "state"),
            Some("sensitive_domain")
        );
        assert_eq!(
            classify_sensitive("docs.example.com", "id_token"),
            Some("sensitive_cookie_name")
        );
        assert_eq!(
            classify_sensitive("docs.example.com", "refresh_token"),
            Some("sensitive_cookie_name")
        );
        assert_eq!(
            classify_sensitive("docs.example.com", "stripe_mid"),
            Some("sensitive_cookie_name")
        );
        assert_eq!(
            classify_sensitive("docs.example.com", "sso_ticket"),
            Some("sensitive_cookie_name")
        );

        // Normal non-sensitive domains and cookies pass through.
        assert_eq!(classify_sensitive("docs.example.com", "theme"), None);
        assert_eq!(classify_sensitive("author.example.com", "locale"), None);
        assert_eq!(classify_sensitive("news.example.org", "visitor_id"), None);
    }

    #[test]
    fn scope_roundtrips_without_secrets() {
        let meta = InheritScopeMeta {
            profile: "research-real".into(),
            domain: "docs.example.com".into(),
            persona: Some("chrome_mac_ja".into()),
            source_browser: "chrome".into(),
            imported_at_unix: 1_750_000_000,
        };
        let encoded = encode_inherit_scope(&meta);
        assert_eq!(decode_inherit_scope(&encoded), Some(meta));
    }

    #[test]
    fn cookie_path_matching_follows_prefix_boundaries() {
        assert!(cookie_path_matches("/anything", "/"));
        assert!(cookie_path_matches("/docs", "/docs"));
        assert!(cookie_path_matches("/docs/guide", "/docs"));
        assert!(cookie_path_matches("/docs/guide", "/docs/"));
        assert!(!cookie_path_matches("/docs-v2", "/docs"));
        assert!(!cookie_path_matches("/other", "/docs"));
    }

    #[test]
    #[ignore = "manual release micro-benchmark for Loop 3 Track L3-07"]
    fn bench_profile_inherit_hot_paths() {
        use std::hint::black_box;
        use std::time::Instant;

        // Build 2,000-cookie Netscape export & JSON fixture
        let mut netscape = String::with_capacity(2000 * 96);
        netscape.push_str("# Netscape HTTP Cookie File\n");
        let mut json_items = Vec::with_capacity(2000);
        for i in 0..2000 {
            let domain = match i % 5 {
                0 => format!(".docs{}.example.com", i % 20),
                1 => format!(".checkout{}.stripe.com", i % 10),
                2 => format!(".news{}.example.org", i % 25),
                3 => format!(".sso.corp{}.example.com", i % 10),
                _ => format!(".app{}.example.net", i % 30),
            };
            let name = match i % 7 {
                0 => format!("id_token_{i}"),
                1 => format!("pref_theme_{i}"),
                2 => format!("visitor_session_{i}"),
                3 => format!("refresh_token_{i}"),
                _ => format!("cookie_key_{i}"),
            };
            let prefix = if i % 3 == 0 { "#HttpOnly_" } else { "" };
            let path = if i % 4 == 0 { "/docs" } else { "/" };
            let secure = if i % 2 == 0 { "TRUE" } else { "FALSE" };
            netscape.push_str(&format!(
                "{prefix}{domain}\tTRUE\t{path}\t{secure}\t1900000000\t{name}\tvalue_payload_{i:06}\n"
            ));
            json_items.push(json!({
                "domain": domain,
                "name": name,
                "value": format!("value_payload_{i:06}"),
                "path": path,
                "secure": i % 2 == 0,
                "httpOnly": i % 3 == 0,
                "expirationDate": 1900000000.0
            }));
        }
        let json_fixture = json!({
            "browser": "Chrome",
            "cookies": json_items,
        })
        .to_string();

        // 1. Netscape parse x 20 iters
        let t0 = Instant::now();
        let mut ns_count = 0usize;
        for _ in 0..20 {
            let parsed = parse_browser_export(black_box(&netscape)).unwrap();
            ns_count += parsed.cookies.len();
        }
        let ns_us = t0.elapsed().as_micros();

        // 2. JSON parse x 20 iters
        let t1 = Instant::now();
        let mut js_count = 0usize;
        for _ in 0..20 {
            let parsed = parse_browser_export(black_box(&json_fixture)).unwrap();
            js_count += parsed.cookies.len();
        }
        let js_us = t1.elapsed().as_micros();

        let parsed = parse_browser_export(&netscape).unwrap();

        // 3. classify_sensitive x 50 iters over 2,000 cookies
        let t2 = Instant::now();
        let mut sens_hits = 0usize;
        for _ in 0..50 {
            for c in &parsed.cookies {
                if classify_sensitive(black_box(&c.domain), black_box(&c.name)).is_some() {
                    sens_hits += 1;
                }
            }
        }
        let sens_us = t2.elapsed().as_micros();

        // 4. build_encrypted_cookie_payload x 20 iters over 2,000 cookies
        let t3 = Instant::now();
        let mut payload_bytes = 0usize;
        for _ in 0..20 {
            for c in &parsed.cookies {
                let s = build_encrypted_cookie_payload(
                    "bench-prof",
                    black_box(c),
                    Some("chrome_mac_ja"),
                    "chrome",
                    1_750_000_000,
                )
                .unwrap();
                payload_bytes += s.len();
            }
        }
        let payload_us = t3.elapsed().as_micros();

        // 5. decode_inherit_scope + domain/path matching + Cookie header formatting across 2,000 keys x 20 iters
        let keys: Vec<(String, String)> = parsed
            .cookies
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let prof = if i % 2 == 0 {
                    "target-prof"
                } else {
                    "other-prof"
                };
                let meta = InheritScopeMeta {
                    profile: prof.to_owned(),
                    domain: c.domain.clone(),
                    persona: Some("chrome_mac_ja".to_owned()),
                    source_browser: "chrome".to_owned(),
                    imported_at_unix: 1_750_000_000,
                };
                (encode_inherit_scope(&meta), c.name.clone())
            })
            .collect();
        let pairs: Vec<(String, String)> = parsed
            .cookies
            .iter()
            .take(500)
            .map(|c| (c.name.clone(), c.value.clone()))
            .collect();
        let t4 = Instant::now();
        let mut scope_hits = 0usize;
        let mut hdr_bytes = 0usize;
        for _ in 0..20 {
            for (scope, _name) in &keys {
                if let Some(meta) = decode_inherit_scope_ref(black_box(scope)) {
                    if meta.profile == "target-prof"
                        && domain_matches("docs0.example.com", meta.domain)
                    {
                        scope_hits += 1;
                    }
                }
            }
            let cookie_header = format_cookie_header(black_box(&pairs));
            hdr_bytes += black_box(cookie_header.len());
        }
        let scope_hdr_us = t4.elapsed().as_micros();

        println!(
            "BENCH_INHERIT netscape_us={ns_us} count={ns_count} | json_us={js_us} count={js_count} | sensitive_us={sens_us} hits={sens_hits} | enc_payload_us={payload_us} bytes={payload_bytes} | scope_hdr_us={scope_hdr_us} hits={scope_hits} hdr_bytes={hdr_bytes}"
        );
    }
}
