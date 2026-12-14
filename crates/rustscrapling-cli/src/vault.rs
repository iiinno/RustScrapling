//! Read-Only Auth Vault CLI, domain-scoped encrypted credential profiles,
//! zero-exposure redaction, and physical Read-Only request guards (#293).
//!
//! Credentials (cookies, bearer tokens, custom headers, or JSON bundles) are
//! stored in an owner-only (`0600`) AEAD-encrypted file backed by
//! `rustscrapling_fetch::LocalVault` (`ChaCha20-Poly1305` + PBKDF2-HMAC-SHA256).
//! Secrets never travel through argv, stdout, stderr, or AI-facing JSON output,
//! and requests authenticated via `--vault-profile` are physically restricted to
//! read-only methods (`GET` / `HEAD`) within the profile's authorized domain.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{BufReader, Read};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Subcommand, ValueEnum};
use rustscrapling_fetch::{LocalVault, VaultConfig};
use rustscrapling_http::HttpRequest;
use serde_json::{json, Value};
use url::Url;

pub const VAULT_PATH_ENV: &str = "RUSTSCRAPLING_VAULT_PATH";
pub const VAULT_PASSPHRASE_ENV: &str = "RUSTSCRAPLING_VAULT_PASSPHRASE";
pub const DEFAULT_VAULT_FILENAME: &str = "rustscrapling_vault.json";
pub const REDACTED_MARKER: &str = "[REDACTED]";

const AUTH_SCOPE_PREFIX: &str = "auth:";

const SENSITIVE_HEADER_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
    "x-csrf-token",
    "x-xsrf-token",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AuthCredentialKind {
    /// HTTP Cookie header value (e.g. `session=abc; theme=dark`).
    Cookie,
    /// OAuth/JWT Bearer token (sent as `Authorization: Bearer <token>`).
    Bearer,
    /// Custom HTTP header (requires `--header-name`, e.g. `X-API-Key`).
    Header,
    /// JSON object containing any combination of `cookie`, `bearer`, and `headers`.
    Bundle,
}

impl AuthCredentialKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cookie => "cookie",
            Self::Bearer => "bearer",
            Self::Header => "header",
            Self::Bundle => "bundle",
        }
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s {
            "cookie" => Some(Self::Cookie),
            "bearer" => Some(Self::Bearer),
            "header" => Some(Self::Header),
            "bundle" => Some(Self::Bundle),
            _ => None,
        }
    }
}

#[derive(Subcommand)]
pub enum VaultAction {
    /// Add a domain-scoped Read-Only Auth Vault profile (Cookie, Bearer, Header, or JSON bundle).
    ///
    /// Secrets are read from standard input or `--value-file`, and the passphrase
    /// from `RUSTSCRAPLING_VAULT_PASSPHRASE` or `--passphrase-file`, never from argv.
    Add {
        /// Encrypted vault file path (defaults to RUSTSCRAPLING_VAULT_PATH or rustscrapling_vault.json).
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Optional secret-free JSONL audit log path.
        #[arg(long)]
        audit_log: Option<PathBuf>,
        /// Unique profile name (referenced via `--vault-profile <PROFILE>`).
        #[arg(long)]
        profile: String,
        /// Authorized domain or host (e.g. `docs.example.com` or `127.0.0.1`).
        #[arg(long)]
        domain: String,
        /// Credential type stored in this profile.
        #[arg(long, value_enum, default_value_t = AuthCredentialKind::Cookie)]
        kind: AuthCredentialKind,
        /// Header name when `--kind header` is selected (e.g. `X-API-Key`).
        #[arg(long)]
        header_name: Option<String>,
        /// Read the credential secret from this file instead of standard input.
        #[arg(long)]
        value_file: Option<PathBuf>,
        /// Read the vault passphrase from this file instead of RUSTSCRAPLING_VAULT_PASSPHRASE.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
        /// Optional Unix epoch timestamp (seconds) when this session expires.
        #[arg(long)]
        expires_at: Option<u64>,
        /// Optional TTL in seconds from now until this session expires.
        #[arg(long, conflicts_with = "expires_at")]
        ttl_secs: Option<u64>,
    },
    /// Encrypt and store a raw credential scoped to a domain or service.
    ///
    /// The secret is read from standard input (or --value-file) and the
    /// passphrase from RUSTSCRAPLING_VAULT_PASSPHRASE (or --passphrase-file),
    /// never from the command line, where `ps` and shell history would keep them.
    Set {
        #[arg(long)]
        vault: Option<PathBuf>,
        #[arg(long)]
        audit_log: Option<PathBuf>,
        #[arg(long)]
        scope: String,
        #[arg(long)]
        key_id: String,
        /// Read the secret from this file instead of standard input.
        #[arg(long)]
        value_file: Option<PathBuf>,
        /// Read the passphrase from this file instead of RUSTSCRAPLING_VAULT_PASSPHRASE.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
    },
    /// List stored vault entries and auth profiles without revealing secret values.
    List {
        #[arg(long)]
        vault: Option<PathBuf>,
    },
    /// Show vault health, file permissions (0600), and profile status without revealing secrets.
    Status {
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Filter status to a single profile name.
        #[arg(long)]
        profile: Option<String>,
        /// Filter status to a single domain.
        #[arg(long)]
        domain: Option<String>,
        /// Optional passphrase file to verify decryptability and session expiry without exposing secrets.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
    },
    /// Remove a stored Read-Only Auth Vault profile.
    #[command(alias = "rm")]
    Remove {
        #[arg(long)]
        vault: Option<PathBuf>,
        #[arg(long)]
        audit_log: Option<PathBuf>,
        /// Profile name to remove.
        #[arg(long)]
        profile: String,
        /// Optional domain disambiguator when multiple domains share a profile name.
        #[arg(long)]
        domain: Option<String>,
    },
    /// Delete a stored raw credential by `(scope, key_id)`.
    Delete {
        #[arg(long)]
        vault: Option<PathBuf>,
        #[arg(long)]
        audit_log: Option<PathBuf>,
        #[arg(long)]
        scope: String,
        #[arg(long)]
        key_id: String,
    },
    /// Selective real browser profile inheritance (default-deny, encrypted, persona-bound).
    Inherit {
        #[command(subcommand)]
        action: crate::profile_inherit::InheritAction,
    },
}

#[derive(Debug, Clone)]
pub struct VaultAuthPayload {
    pub version: u32,
    pub profile: String,
    pub domain: String,
    pub kind: AuthCredentialKind,
    pub cookie: Option<String>,
    pub bearer: Option<String>,
    pub headers: Vec<(String, String)>,
    pub read_only: bool,
    pub created_at_unix: u64,
    pub expires_at_unix: Option<u64>,
}

/// Append a JSON-escaped string literal (including surrounding quotes) directly
/// into `out` without allocating an intermediate `serde_json::Value`.
#[inline]
pub(crate) fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    if !s.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20) {
        out.push_str(s);
        out.push('"');
        return;
    }
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl VaultAuthPayload {
    fn to_json_string(&self) -> Result<String, String> {
        let mut cap = 128
            + self.profile.len()
            + self.domain.len()
            + self.cookie.as_ref().map_or(0, |s| s.len() + 14)
            + self.bearer.as_ref().map_or(0, |s| s.len() + 14);
        for (k, v) in &self.headers {
            cap += k.len() + v.len() + 8;
        }
        let mut out = String::with_capacity(cap);
        out.push('{');
        out.push_str("\"created_at_unix\":");
        let _ = write!(out, "{}", self.created_at_unix);
        out.push_str(",\"domain\":");
        push_json_str(&mut out, &self.domain);
        if let Some(exp) = self.expires_at_unix {
            out.push_str(",\"expires_at_unix\":");
            let _ = write!(out, "{exp}");
        }
        if !self.headers.is_empty() {
            out.push_str(",\"headers\":[");
            for (i, (k, v)) in self.headers.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('[');
                push_json_str(&mut out, k);
                out.push(',');
                push_json_str(&mut out, v);
                out.push(']');
            }
            out.push(']');
        }
        out.push_str(",\"kind\":");
        push_json_str(&mut out, self.kind.as_str());
        if let Some(ref b) = self.bearer {
            out.push_str(",\"bearer\":");
            push_json_str(&mut out, b);
        }
        if let Some(ref c) = self.cookie {
            out.push_str(",\"cookie\":");
            push_json_str(&mut out, c);
        }
        out.push_str(",\"profile\":");
        push_json_str(&mut out, &self.profile);
        out.push_str(",\"read_only\":");
        out.push_str(if self.read_only { "true" } else { "false" });
        out.push_str(",\"version\":");
        let _ = write!(out, "{}", self.version);
        out.push('}');
        Ok(out)
    }

    fn from_json_str(raw: &str) -> Result<Self, String> {
        let val: Value =
            serde_json::from_str(raw).map_err(|e| format!("parsing vault payload JSON: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "vault payload must be a JSON object".to_string())?;
        let version = obj.get("version").and_then(Value::as_u64).unwrap_or(1) as u32;
        let profile = obj
            .get("profile")
            .and_then(Value::as_str)
            .ok_or_else(|| "vault payload missing profile".to_string())?
            .to_owned();
        let domain = obj
            .get("domain")
            .and_then(Value::as_str)
            .ok_or_else(|| "vault payload missing domain".to_string())?
            .to_owned();
        let kind_str = obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| "vault payload missing kind".to_string())?;
        let kind = AuthCredentialKind::from_str_name(kind_str)
            .ok_or_else(|| format!("unknown vault credential kind '{kind_str}'"))?;
        let cookie = obj.get("cookie").and_then(Value::as_str).map(str::to_owned);
        let bearer = obj.get("bearer").and_then(Value::as_str).map(str::to_owned);
        let headers = parse_headers_field(obj.get("headers"))?;
        let read_only = obj
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let created_at_unix = obj
            .get("created_at_unix")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let expires_at_unix = obj.get("expires_at_unix").and_then(Value::as_u64);
        Ok(Self {
            version,
            profile,
            domain,
            kind,
            cookie,
            bearer,
            headers,
            read_only,
            created_at_unix,
            expires_at_unix,
        })
    }
}

fn parse_headers_field(val: Option<&Value>) -> Result<Vec<(String, String)>, String> {
    let Some(v) = val else {
        return Ok(Vec::new());
    };
    match v {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let pair = item.as_array().ok_or_else(|| {
                    "headers array entries must be [name, value] pairs".to_string()
                })?;
                if pair.len() != 2 {
                    return Err("headers array entries must have length 2".into());
                }
                let k = pair[0]
                    .as_str()
                    .ok_or_else(|| "header name must be a string".to_string())?;
                let val = pair[1]
                    .as_str()
                    .ok_or_else(|| "header value must be a string".to_string())?;
                out.push((k.to_owned(), val.to_owned()));
            }
            Ok(out)
        }
        Value::Object(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, val) in map {
                let s = val
                    .as_str()
                    .ok_or_else(|| format!("header '{k}' value must be a string"))?;
                out.push((k.clone(), s.to_owned()));
            }
            Ok(out)
        }
        _ => Err("headers field must be an array of [name, value] pairs or an object".into()),
    }
}

#[derive(Debug)]
struct BundleInput {
    cookie: Option<String>,
    bearer: Option<String>,
    headers: Vec<(String, String)>,
}

impl BundleInput {
    fn from_json_str(raw: &str) -> Result<Self, String> {
        let val: Value = serde_json::from_str(raw)
            .map_err(|e| format!("parsing --kind bundle JSON payload: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "--kind bundle payload must be a JSON object".to_string())?;
        let cookie = obj.get("cookie").and_then(Value::as_str).map(str::to_owned);
        let bearer = obj.get("bearer").and_then(Value::as_str).map(str::to_owned);
        let headers = parse_headers_field(obj.get("headers"))?;
        Ok(Self {
            cookie,
            bearer,
            headers,
        })
    }
}

/// Decrypted auth credentials bound to a single request, with secret redaction
/// helpers to guarantee zero exposure in stdout, stderr, or JSON output.
#[derive(Debug, Clone)]
pub struct ResolvedVaultAuth {
    pub profile: String,
    pub domain: String,
    pub kind: AuthCredentialKind,
    pub read_only: bool,
    pub headers: Vec<(String, String)>,
    pub persona: Option<String>,
    pub inherited: bool,
    secrets: Vec<String>,
}

impl ResolvedVaultAuth {
    pub(crate) fn from_inherited(
        profile: String,
        domain: String,
        headers: Vec<(String, String)>,
        secrets: Vec<String>,
        persona: Option<String>,
    ) -> Self {
        Self {
            profile,
            domain,
            kind: AuthCredentialKind::Cookie,
            read_only: true,
            headers,
            persona,
            inherited: true,
            secrets,
        }
    }

    /// Attach vault credentials to an outgoing HTTP request.
    pub fn apply_to_http_request(&self, mut req: HttpRequest) -> HttpRequest {
        for (name, value) in &self.headers {
            req = req.header(name.clone(), value.clone());
        }
        req
    }

    /// Secret-free metadata suitable for attaching to CLI JSON output.
    pub fn metadata_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("profile".into(), json!(self.profile));
        obj.insert("domain".into(), json!(self.domain));
        obj.insert("kind".into(), json!(self.kind.as_str()));
        obj.insert("read_only".into(), json!(self.read_only));
        if self.inherited {
            obj.insert("inherited".into(), json!(true));
        }
        if let Some(ref p) = self.persona {
            obj.insert("persona".into(), json!(p));
        }
        Value::Object(obj)
    }

    /// Replace any occurrence of a vault secret in `text` with `[REDACTED]`.
    pub fn redact_text(&self, text: &str) -> String {
        redact_secrets(text, &self.secrets)
    }

    /// Redact any vault secrets from HTTP response headers and mask sensitive header values.
    pub fn redact_response_headers(&self, headers: &mut [(String, String)]) {
        let sorted = prepare_sorted_secrets(&self.secrets);
        for (name, value) in headers.iter_mut() {
            if is_sensitive_header(name) {
                *value = REDACTED_MARKER.to_owned();
            } else if let Cow::Owned(redacted) = redact_secrets_prepared(value, &sorted) {
                *value = redacted;
            }
        }
    }

    /// Recursively redact any vault secrets from a JSON value.
    pub fn redact_json(&self, value: &mut Value) {
        redact_json_value(value, &self.secrets);
    }

    /// Redact any vault secrets from raw response body bytes (UTF-8 lossy-safe replacement).
    pub fn redact_bytes(&self, body: &mut Vec<u8>) {
        if self.secrets.is_empty() || body.is_empty() {
            return;
        }
        let sorted = prepare_sorted_secrets(&self.secrets);
        if sorted.is_empty() {
            return;
        }
        if let Ok(text) = std::str::from_utf8(body) {
            if let Cow::Owned(redacted) = redact_secrets_prepared(text, &sorted) {
                *body = redacted.into_bytes();
            }
        }
    }

    /// Structured `auth_required` error when upstream returns 401/403 (session expired).
    pub fn session_expired_error(&self, status: u16) -> String {
        structured_error(
            "auth_required",
            &format!(
                "Vault profile '{}' for domain '{}' was rejected by upstream (HTTP {status}); the session may have expired",
                self.profile, self.domain
            ),
            &format!(
                "Refresh credentials with `rscr vault add --profile {} --domain {}` or re-authenticate via `rscr auth login`",
                self.profile, self.domain
            ),
        )
    }
}

pub fn resolve_vault_path(cli_path: Option<&Path>) -> PathBuf {
    if let Some(p) = cli_path {
        return p.to_path_buf();
    }
    if let Ok(env_path) = std::env::var(VAULT_PATH_ENV) {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from(DEFAULT_VAULT_FILENAME)
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn trim_line_end(mut text: String) -> String {
    while text.ends_with('\n') || text.ends_with('\r') {
        text.pop();
    }
    text
}

fn read_secret_line(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path)
        .map_err(|e| format!("reading secret file {}: {e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut raw = String::new();
    reader
        .read_to_string(&mut raw)
        .map_err(|e| format!("reading secret file {}: {e}", path.display()))?;
    Ok(trim_line_end(raw))
}

pub(crate) fn structured_error(kind: &str, message: &str, hint: &str) -> String {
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

#[inline]
fn strip_host_decorations(raw: &str) -> &str {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
}

#[inline]
fn looks_like_ip_candidate(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    bytes.contains(&b':') || bytes.iter().all(|b| b.is_ascii_digit() || *b == b'.')
}

/// Normalize a domain or URL into a canonical lowercase host without port or trailing dot.
pub fn normalize_domain(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("vault domain cannot be empty".into());
    }
    let parsed_url;
    let host_slice = if trimmed.contains("://") {
        parsed_url =
            Url::parse(trimmed).map_err(|e| format!("invalid domain/URL '{trimmed}': {e}"))?;
        parsed_url
            .host_str()
            .ok_or_else(|| format!("URL '{trimmed}' has no host"))?
    } else {
        trimmed
    };
    let stripped = strip_host_decorations(host_slice);
    if stripped.is_empty() {
        return Err("vault domain cannot be empty".into());
    }
    if stripped.contains("::") && stripped.parse::<IpAddr>().is_err() {
        return Err("vault domain cannot contain `::`".into());
    }
    let mut has_upper = false;
    for ch in stripped.chars() {
        if ch == '*' || ch == '/' || ch.is_whitespace() {
            let cleaned = stripped.to_ascii_lowercase();
            return Err(format!(
                "vault domain '{cleaned}' must be a concrete hostname or IP without wildcards or paths"
            ));
        }
        if ch.is_control() {
            return Err("vault domain cannot contain control characters".into());
        }
        if ch.is_ascii_uppercase() {
            has_upper = true;
        }
    }
    if has_upper {
        Ok(stripped.to_ascii_lowercase())
    } else {
        Ok(stripped.to_owned())
    }
}

pub(crate) fn validate_profile_name(profile: &str) -> Result<String, String> {
    let trimmed = profile.trim();
    if trimmed.is_empty() {
        return Err("vault profile name cannot be empty".into());
    }
    if trimmed.contains("::") || trimmed.chars().any(char::is_control) {
        return Err("vault profile name contains invalid characters".into());
    }
    Ok(trimmed.to_owned())
}

fn validate_header_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("header name cannot be empty".into());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("invalid HTTP header name '{trimmed}'"));
    }
    Ok(trimmed.to_owned())
}

/// Returns `true` when `target_host` is authorized for `allowed_domain`.
/// Exact host match is always allowed; subdomain match (`a.example.com` for
/// `example.com`) is allowed for DNS hostnames but never for IP addresses.
pub fn domain_matches(target_host: &str, allowed_domain: &str) -> bool {
    let target = strip_host_decorations(target_host);
    let allowed = strip_host_decorations(allowed_domain);
    if target.is_empty() || allowed.is_empty() {
        return false;
    }
    if target.eq_ignore_ascii_case(allowed) {
        return true;
    }
    if target.len() <= allowed.len() {
        return false;
    }
    let split = target.len() - allowed.len();
    if target.as_bytes()[split - 1] != b'.' || !target[split..].eq_ignore_ascii_case(allowed) {
        return false;
    }
    if (looks_like_ip_candidate(allowed) && allowed.parse::<IpAddr>().is_ok())
        || (looks_like_ip_candidate(target) && target.parse::<IpAddr>().is_ok())
    {
        return false;
    }
    true
}

/// Physical Read-Only + Domain Boundary guard executed BEFORE any vault-authenticated
/// network request is sent.
#[allow(dead_code)]
pub fn enforce_read_only_guard(
    method: &str,
    target_url: &str,
    has_request_body: bool,
    allowed_domain: &str,
    profile: &str,
    read_only: bool,
) -> Result<(), String> {
    enforce_read_only_method_and_body(method, has_request_body, profile, read_only)?;
    let parsed = Url::parse(target_url).map_err(|e| {
        structured_error(
            "invalid_request",
            &format!("Invalid target URL '{target_url}': {e}"),
            "Provide a full http:// or https:// URL",
        )
    })?;
    enforce_read_only_host(&parsed, target_url, allowed_domain, profile)
}

/// Variant of [`enforce_read_only_guard`] reusing an already-parsed [`Url`]
/// to avoid redundant URL parsing inside per-cookie loops.
pub(crate) fn enforce_read_only_guard_parsed(
    method: &str,
    parsed_url: &Url,
    target_url: &str,
    has_request_body: bool,
    allowed_domain: &str,
    profile: &str,
    read_only: bool,
) -> Result<(), String> {
    enforce_read_only_method_and_body(method, has_request_body, profile, read_only)?;
    enforce_read_only_host(parsed_url, target_url, allowed_domain, profile)
}

#[inline]
fn enforce_read_only_method_and_body(
    method: &str,
    has_request_body: bool,
    profile: &str,
    read_only: bool,
) -> Result<(), String> {
    if read_only {
        let method_trimmed = method.trim();
        if !(method_trimmed.eq_ignore_ascii_case("GET")
            || method_trimmed.eq_ignore_ascii_case("HEAD"))
        {
            let method_upper = method_trimmed.to_ascii_uppercase();
            return Err(structured_error(
                "blocked_by_policy",
                &format!(
                    "Read-Only Auth Vault profile '{profile}' blocks mutating HTTP method '{method_upper}'; only GET and HEAD are permitted"
                ),
                "Use a read-only command (get, auto, md) when authenticating with --vault-profile",
            ));
        }
        if has_request_body {
            return Err(structured_error(
                "blocked_by_policy",
                &format!(
                    "Read-Only Auth Vault profile '{profile}' blocks requests carrying a --data body"
                ),
                "Remove --data when using a Read-Only Auth Vault profile",
            ));
        }
    }
    Ok(())
}

#[inline]
fn enforce_read_only_host(
    parsed: &Url,
    target_url: &str,
    allowed_domain: &str,
    profile: &str,
) -> Result<(), String> {
    let target_host = parsed.host_str().ok_or_else(|| {
        structured_error(
            "invalid_request",
            &format!("Target URL '{target_url}' is missing a host"),
            "Provide a full http:// or https:// URL",
        )
    })?;
    if !domain_matches(target_host, allowed_domain) {
        return Err(structured_error(
            "blocked_by_policy",
            &format!(
                "Read-Only Auth Vault profile '{profile}' is scoped to domain '{allowed_domain}' and refuses sending credentials to '{target_host}'"
            ),
            &format!(
                "Target a URL under '{allowed_domain}' or add a dedicated vault profile for '{target_host}'"
            ),
        ));
    }
    Ok(())
}

#[inline]
pub(crate) fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    let first = nb[0];
    let rest = &nb[1..];
    let limit = hb.len() - nb.len();
    for i in 0..=limit {
        if hb[i].to_ascii_lowercase() == first && hb[i + 1..i + nb.len()].eq_ignore_ascii_case(rest)
        {
            return true;
        }
    }
    false
}

pub fn is_sensitive_header(name: &str) -> bool {
    let trimmed = name.trim();
    SENSITIVE_HEADER_NAMES
        .iter()
        .any(|h| trimmed.eq_ignore_ascii_case(h))
        || contains_ascii_case_insensitive(trimmed, "token")
        || contains_ascii_case_insensitive(trimmed, "secret")
        || contains_ascii_case_insensitive(trimmed, "cookie")
        || contains_ascii_case_insensitive(trimmed, "auth")
}

fn prepare_sorted_secrets(secrets: &[String]) -> Vec<&str> {
    let mut sorted: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|s| s.len() >= 4)
        .collect();
    sorted.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
    sorted.dedup();
    sorted
}

fn redact_secrets_prepared<'a>(text: &'a str, sorted_secrets: &[&str]) -> Cow<'a, str> {
    if text.is_empty() || sorted_secrets.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut owned: Option<String> = None;
    for &secret in sorted_secrets {
        match owned.as_mut() {
            None => {
                if text.contains(secret) {
                    owned = Some(text.replace(secret, REDACTED_MARKER));
                }
            }
            Some(buf) => {
                if buf.contains(secret) {
                    *buf = buf.replace(secret, REDACTED_MARKER);
                }
            }
        }
    }
    match owned {
        Some(buf) => Cow::Owned(buf),
        None => Cow::Borrowed(text),
    }
}

/// Replace all occurrences of `secrets` (longest first) with `[REDACTED]`.
pub fn redact_secrets(text: &str, secrets: &[String]) -> String {
    if text.is_empty() || secrets.is_empty() {
        return text.to_owned();
    }
    let sorted = prepare_sorted_secrets(secrets);
    redact_secrets_prepared(text, &sorted).into_owned()
}

fn redact_json_value_prepared(value: &mut Value, sorted_secrets: &[&str]) {
    match value {
        Value::String(s) => {
            if let Cow::Owned(redacted) = redact_secrets_prepared(s, sorted_secrets) {
                *s = redacted;
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_json_value_prepared(item, sorted_secrets);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if k == "headers" {
                    if let Value::Array(pairs) = v {
                        for pair in pairs.iter_mut() {
                            if let Value::Array(kv) = pair {
                                if kv.len() == 2 {
                                    let sensitive = kv[0].as_str().is_some_and(is_sensitive_header);
                                    if sensitive {
                                        kv[1] = Value::String(REDACTED_MARKER.to_owned());
                                        continue;
                                    }
                                }
                            }
                            redact_json_value_prepared(pair, sorted_secrets);
                        }
                        continue;
                    }
                }
                redact_json_value_prepared(v, sorted_secrets);
            }
        }
        _ => {}
    }
}

pub fn redact_json_value(value: &mut Value, secrets: &[String]) {
    if secrets.is_empty() {
        return;
    }
    let sorted = prepare_sorted_secrets(secrets);
    if sorted.is_empty() {
        return;
    }
    redact_json_value_prepared(value, &sorted);
}

fn collect_secrets_from_payload(payload: &VaultAuthPayload) -> Vec<String> {
    let mut secrets = Vec::new();
    if let Some(cookie) = &payload.cookie {
        let trimmed = cookie.trim();
        if !trimmed.is_empty() {
            secrets.push(trimmed.to_owned());
            for part in trimmed.split(';') {
                if let Some((_, val)) = part.split_once('=') {
                    let v = val.trim();
                    if v.len() >= 4 {
                        secrets.push(v.to_owned());
                    }
                }
            }
        }
    }
    if let Some(bearer) = &payload.bearer {
        let raw = bearer.trim();
        let token = raw
            .strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))
            .unwrap_or(raw)
            .trim();
        if !token.is_empty() {
            secrets.push(token.to_owned());
            secrets.push(format!("Bearer {token}"));
        }
    }
    for (_, val) in &payload.headers {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            secrets.push(trimmed.to_owned());
        }
    }
    secrets
}

fn build_headers_from_payload(payload: &VaultAuthPayload) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if let Some(cookie) = &payload.cookie {
        let trimmed = cookie.trim();
        if !trimmed.is_empty() {
            headers.push(("Cookie".to_owned(), trimmed.to_owned()));
        }
    }
    if let Some(bearer) = &payload.bearer {
        let raw = bearer.trim();
        let token = raw
            .strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))
            .unwrap_or(raw)
            .trim();
        if !token.is_empty() {
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
    }
    for (name, val) in &payload.headers {
        headers.push((name.clone(), val.clone()));
    }
    headers
}

fn auth_scope_for_domain(domain: &str) -> String {
    format!("{AUTH_SCOPE_PREFIX}{domain}")
}

fn domain_from_auth_scope(scope: &str) -> Option<&str> {
    scope.strip_prefix(AUTH_SCOPE_PREFIX)
}

pub(crate) fn read_passphrase(passphrase_file: Option<&Path>) -> Result<String, String> {
    match passphrase_file {
        Some(path) => read_secret_line(path),
        None => std::env::var(VAULT_PASSPHRASE_ENV).map_err(|_| {
            format!("passphrase required via {VAULT_PASSPHRASE_ENV} or --passphrase-file")
        }),
    }
}

fn read_secret_input(
    value_file: Option<&Path>,
    no_input: bool,
    command_label: &str,
) -> Result<String, String> {
    match value_file {
        Some(path) => read_secret_line(path),
        None => {
            crate::batch_explain::guard_no_input_stdin(
                no_input,
                false,
                command_label,
                "Pass --value-file <PATH> or pipe the secret on stdin",
            )?;
            let mut raw = String::new();
            std::io::stdin()
                .read_to_string(&mut raw)
                .map_err(|e| format!("reading the secret from standard input: {e}"))?;
            Ok(trim_line_end(raw))
        }
    }
}

/// Store an extracted bundle of credentials (cookie, bearer token, custom
/// sensitive headers) under a domain-scoped Read-Only Auth Vault profile.
/// Secrets are encrypted immediately and never echoed to stdout or stderr.
pub fn store_bundle_profile(
    profile: &str,
    domain: &str,
    cookie: Option<String>,
    bearer: Option<String>,
    headers: Vec<(String, String)>,
    vault_path: Option<&Path>,
    passphrase_file: Option<&Path>,
) -> Result<PathBuf, String> {
    let profile = validate_profile_name(profile)?;
    let domain = normalize_domain(domain)?;
    let pass = read_passphrase(passphrase_file)?;
    for (name, _) in &headers {
        validate_header_name(name)?;
    }
    let payload = VaultAuthPayload {
        version: 1,
        profile: profile.clone(),
        domain: domain.clone(),
        kind: AuthCredentialKind::Bundle,
        cookie,
        bearer,
        headers,
        read_only: true,
        created_at_unix: now_unix_secs(),
        expires_at_unix: None,
    };
    let encoded = payload.to_json_string()?;
    let path = resolve_vault_path(vault_path);
    let v = LocalVault::new(VaultConfig {
        vault_path: path.clone(),
        audit_log_path: None,
    });
    let scope = auth_scope_for_domain(&domain);
    v.set_secret(pass.as_bytes(), &scope, &profile, &encoded)?;
    Ok(path)
}

/// Resolve and decrypt a vault auth profile for an outgoing CLI request,
/// enforcing Read-Only and domain-boundary guards before decryption.
pub fn resolve_profile_for_request(
    profile: &str,
    vault_path: Option<&Path>,
    method: &str,
    target_url: &str,
    has_request_body: bool,
) -> Result<ResolvedVaultAuth, String> {
    let profile = validate_profile_name(profile).map_err(|msg| {
        structured_error(
            "invalid_request",
            &msg,
            "Provide a valid --vault-profile name",
        )
    })?;
    let path = resolve_vault_path(vault_path);
    let vault = LocalVault::new(VaultConfig::new(&path));
    let keys = vault.list_keys().map_err(|e| {
        structured_error(
            "auth_required",
            &format!("Failed to read vault metadata: {e}"),
            "Check the vault file path and permissions",
        )
    })?;
    let parsed_url = Url::parse(target_url).map_err(|e| {
        structured_error(
            "invalid_request",
            &format!("Invalid target URL '{target_url}': {e}"),
            "Provide a full http:// or https:// URL",
        )
    })?;
    let matches: Vec<(String, String)> = keys
        .iter()
        .filter_map(|(scope, key_id)| {
            let domain = domain_from_auth_scope(scope)?;
            (key_id == &profile).then(|| (scope.clone(), domain.to_owned()))
        })
        .collect();
    if matches.is_empty() {
        if let Some(inherited_auth) = crate::profile_inherit::resolve_inherited_profile_for_request(
            &profile,
            &vault,
            &keys,
            method,
            target_url,
            &parsed_url,
            has_request_body,
        )? {
            return Ok(inherited_auth);
        }
        return Err(structured_error(
            "auth_required",
            &format!(
                "Auth Vault profile '{profile}' was not found in {}",
                path.display()
            ),
            &format!(
                "Add it with `rscr vault add --profile {profile} --domain <DOMAIN> --kind cookie|bearer|header` or `rscr vault inherit import --profile {profile} --allow-domain <DOMAIN>`"
            ),
        ));
    }
    let target_host = parsed_url.host_str().unwrap_or("");
    let (scope, domain) = matches
        .iter()
        .find(|(_, d)| domain_matches(target_host, d))
        .unwrap_or(&matches[0])
        .clone();

    // Enforce physical Read-Only & Domain Boundary guards BEFORE decrypting secrets.
    enforce_read_only_guard_parsed(
        method,
        &parsed_url,
        target_url,
        has_request_body,
        &domain,
        &profile,
        true,
    )?;

    let passphrase = std::env::var(VAULT_PASSPHRASE_ENV).map_err(|_| {
        structured_error(
            "auth_required",
            &format!(
                "Vault passphrase is required in {VAULT_PASSPHRASE_ENV} to unlock profile '{profile}'"
            ),
            &format!("Export {VAULT_PASSPHRASE_ENV} before running with --vault-profile"),
        )
    })?;
    let raw_payload = vault
        .get_secret(passphrase.as_bytes(), &scope, &profile, Some(target_host))
        .map_err(|e| {
            structured_error(
                "auth_required",
                &format!("Failed to unlock vault profile '{profile}': {e}"),
                &format!("Verify {VAULT_PASSPHRASE_ENV} matches the vault passphrase"),
            )
        })?
        .ok_or_else(|| {
            structured_error(
                "auth_required",
                &format!("Auth Vault profile '{profile}' no longer exists"),
                &format!("Re-add it with `rscr vault add --profile {profile} --domain {domain}`"),
            )
        })?;
    let payload = VaultAuthPayload::from_json_str(&raw_payload).map_err(|_| {
        structured_error(
            "auth_required",
            &format!("Auth Vault profile '{profile}' has a malformed encrypted payload"),
            &format!("Recreate it with `rscr vault add --profile {profile} --domain {domain}`"),
        )
    })?;

    // Re-check against the decrypted payload's read_only flag and domain.
    enforce_read_only_guard_parsed(
        method,
        &parsed_url,
        target_url,
        has_request_body,
        &payload.domain,
        &payload.profile,
        payload.read_only,
    )?;

    if let Some(exp) = payload.expires_at_unix {
        if now_unix_secs() >= exp {
            return Err(structured_error(
                "auth_required",
                &format!(
                    "Vault session for profile '{}' (domain '{}') has expired",
                    payload.profile, payload.domain
                ),
                &format!(
                    "Refresh credentials with `rscr vault add --profile {} --domain {}` or `rscr auth login`",
                    payload.profile, payload.domain
                ),
            ));
        }
    }

    let headers = build_headers_from_payload(&payload);
    let secrets = collect_secrets_from_payload(&payload);
    Ok(ResolvedVaultAuth {
        profile: payload.profile,
        domain: payload.domain,
        kind: payload.kind,
        read_only: payload.read_only,
        headers,
        persona: None,
        inherited: false,
        secrets,
    })
}

pub(crate) fn file_permissions_info(path: &Path) -> (Option<String>, bool) {
    if !path.exists() {
        return (None, false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(path) {
            Ok(meta) => {
                let mode = meta.permissions().mode() & 0o777;
                (Some(format!("{mode:04o}")), (mode & 0o077) == 0)
            }
            Err(_) => (None, false),
        }
    }
    #[cfg(not(unix))]
    {
        (None, true)
    }
}

pub fn run(action: VaultAction, no_input: bool) -> Result<(), String> {
    match action {
        VaultAction::Add {
            vault,
            audit_log,
            profile,
            domain,
            kind,
            header_name,
            value_file,
            passphrase_file,
            expires_at,
            ttl_secs,
        } => {
            let profile = validate_profile_name(&profile)?;
            let domain = normalize_domain(&domain)?;
            let pass = read_passphrase(passphrase_file.as_deref())?;
            let secret_raw = read_secret_input(value_file.as_deref(), no_input, "vault add")?;
            if secret_raw.trim().is_empty() {
                return Err("the credential secret to store is empty".into());
            }
            let now = now_unix_secs();
            let expires_at_unix =
                expires_at.or_else(|| ttl_secs.map(|ttl| now.saturating_add(ttl)));
            let mut payload = VaultAuthPayload {
                version: 1,
                profile: profile.clone(),
                domain: domain.clone(),
                kind,
                cookie: None,
                bearer: None,
                headers: Vec::new(),
                read_only: true,
                created_at_unix: now,
                expires_at_unix,
            };
            match kind {
                AuthCredentialKind::Cookie => {
                    payload.cookie = Some(secret_raw);
                }
                AuthCredentialKind::Bearer => {
                    let token = secret_raw
                        .trim()
                        .strip_prefix("Bearer ")
                        .or_else(|| secret_raw.trim().strip_prefix("bearer "))
                        .unwrap_or(secret_raw.trim())
                        .to_owned();
                    if token.is_empty() {
                        return Err("bearer token cannot be empty".into());
                    }
                    payload.bearer = Some(token);
                }
                AuthCredentialKind::Header => {
                    let name = header_name.ok_or_else(|| {
                        "--header-name is required when --kind header is used".to_string()
                    })?;
                    let valid_name = validate_header_name(&name)?;
                    payload.headers.push((valid_name, secret_raw));
                }
                AuthCredentialKind::Bundle => {
                    let parsed = BundleInput::from_json_str(&secret_raw)?;
                    if parsed.cookie.is_none()
                        && parsed.bearer.is_none()
                        && parsed.headers.is_empty()
                    {
                        return Err(
                            "bundle JSON must include at least one of cookie, bearer, or headers"
                                .into(),
                        );
                    }
                    for (name, _) in &parsed.headers {
                        validate_header_name(name)?;
                    }
                    payload.cookie = parsed.cookie;
                    payload.bearer = parsed.bearer;
                    payload.headers = parsed.headers;
                }
            }
            let encoded = payload.to_json_string()?;
            let path = resolve_vault_path(vault.as_deref());
            let v = LocalVault::new(VaultConfig {
                vault_path: path.clone(),
                audit_log_path: audit_log,
            });
            let scope = auth_scope_for_domain(&domain);
            v.set_secret(pass.as_bytes(), &scope, &profile, &encoded)?;
            let (permissions_octal, owner_only) = file_permissions_info(&path);
            println!(
                "{}",
                json!({
                    "schema_version": 1,
                    "status": "stored",
                    "profile": profile,
                    "domain": domain,
                    "kind": kind.as_str(),
                    "read_only": true,
                    "expires_at_unix": expires_at_unix,
                    "vault_path": path.to_string_lossy(),
                    "permissions_octal": permissions_octal,
                    "owner_only": owner_only,
                })
            );
            Ok(())
        }
        VaultAction::Set {
            vault,
            audit_log,
            scope,
            key_id,
            value_file,
            passphrase_file,
        } => {
            let pass = read_passphrase(passphrase_file.as_deref())?;
            let value = read_secret_input(value_file.as_deref(), no_input, "vault set")?;
            if value.is_empty() {
                return Err("the secret to store is empty".into());
            }
            let path = resolve_vault_path(vault.as_deref());
            let v = LocalVault::new(VaultConfig {
                vault_path: path,
                audit_log_path: audit_log,
            });
            v.set_secret(pass.as_bytes(), &scope, &key_id, &value)?;
            println!(
                "{}",
                json!({"schema_version": 1, "status": "stored", "scope": scope, "key_id": key_id})
            );
            Ok(())
        }
        VaultAction::List { vault } => {
            let path = resolve_vault_path(vault.as_deref());
            let v = LocalVault::new(VaultConfig::new(&path));
            let keys = v.list_keys()?;
            let profiles: Vec<Value> = keys
                .iter()
                .filter_map(|(scope, key_id)| {
                    let domain = domain_from_auth_scope(scope)?;
                    Some(json!({
                        "profile": key_id,
                        "domain": domain,
                        "read_only": true,
                    }))
                })
                .collect();
            println!(
                "{}",
                json!({
                    "schema_version": 1,
                    "vault_path": path.to_string_lossy(),
                    "entries": keys,
                    "profiles": profiles,
                })
            );
            Ok(())
        }
        VaultAction::Status {
            vault,
            profile,
            domain,
            passphrase_file,
        } => {
            let path = resolve_vault_path(vault.as_deref());
            let exists = path.exists();
            let (permissions_octal, owner_only) = file_permissions_info(&path);
            let v = LocalVault::new(VaultConfig::new(&path));
            let keys = if exists { v.list_keys()? } else { Vec::new() };
            let normalized_domain_filter = domain.as_deref().map(normalize_domain).transpose()?;
            let optional_pass = match passphrase_file.as_deref() {
                Some(p) => Some(read_secret_line(p)?),
                None => std::env::var(VAULT_PASSPHRASE_ENV)
                    .ok()
                    .filter(|s| !s.is_empty()),
            };
            let now = now_unix_secs();
            let mut profiles = Vec::new();
            for (scope, key_id) in &keys {
                let Some(entry_domain) = domain_from_auth_scope(scope) else {
                    continue;
                };
                if let Some(ref p_filter) = profile {
                    if key_id != p_filter {
                        continue;
                    }
                }
                if let Some(ref d_filter) = normalized_domain_filter {
                    if !domain_matches(entry_domain, d_filter) && entry_domain != d_filter {
                        continue;
                    }
                }
                let mut item = json!({
                    "profile": key_id,
                    "domain": entry_domain,
                    "read_only": true,
                    "status": "locked",
                });
                if let Some(ref pass) = optional_pass {
                    match v.get_secret(pass.as_bytes(), scope, key_id, None) {
                        Ok(Some(raw)) => {
                            if let Ok(payload) = VaultAuthPayload::from_json_str(&raw) {
                                let expired = payload.expires_at_unix.is_some_and(|exp| now >= exp);
                                item["kind"] = json!(payload.kind.as_str());
                                item["read_only"] = json!(payload.read_only);
                                item["expires_at_unix"] = json!(payload.expires_at_unix);
                                item["status"] = json!(if expired { "expired" } else { "active" });
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            item["status"] = json!("unlock_failed");
                        }
                    }
                }
                profiles.push(item);
            }
            println!(
                "{}",
                json!({
                    "schema_version": 1,
                    "vault_path": path.to_string_lossy(),
                    "exists": exists,
                    "permissions_octal": permissions_octal,
                    "owner_only": owner_only,
                    "read_only_default": true,
                    "entry_count": keys.len(),
                    "profile_count": profiles.len(),
                    "profiles": profiles,
                })
            );
            Ok(())
        }
        VaultAction::Remove {
            vault,
            audit_log,
            profile,
            domain,
        } => {
            let profile = validate_profile_name(&profile)?;
            let normalized_domain = domain.as_deref().map(normalize_domain).transpose()?;
            let path = resolve_vault_path(vault.as_deref());
            let v = LocalVault::new(VaultConfig {
                vault_path: path.clone(),
                audit_log_path: audit_log,
            });
            let keys = v.list_keys()?;
            let matching_scopes: Vec<(String, String)> = keys
                .into_iter()
                .filter_map(|(scope, key_id)| {
                    let d = domain_from_auth_scope(&scope)?;
                    if key_id != profile {
                        return None;
                    }
                    if let Some(ref filter_d) = normalized_domain {
                        if d != filter_d {
                            return None;
                        }
                    }
                    Some((scope.clone(), d.to_owned()))
                })
                .collect();
            let mut removed_domains = Vec::new();
            for (scope, d) in matching_scopes {
                if v.delete_secret(&scope, &profile)? {
                    removed_domains.push(d);
                }
            }
            println!(
                "{}",
                json!({
                    "schema_version": 1,
                    "removed": !removed_domains.is_empty(),
                    "profile": profile,
                    "domains": removed_domains,
                })
            );
            Ok(())
        }
        VaultAction::Delete {
            vault,
            audit_log,
            scope,
            key_id,
        } => {
            let path = resolve_vault_path(vault.as_deref());
            let v = LocalVault::new(VaultConfig {
                vault_path: path,
                audit_log_path: audit_log,
            });
            let deleted = v.delete_secret(&scope, &key_id)?;
            println!("{}", json!({"schema_version": 1, "deleted": deleted}));
            Ok(())
        }
        VaultAction::Inherit { action } => crate::profile_inherit::run(action, no_input),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_domain_accepts_hosts_urls_and_ips() {
        assert_eq!(
            normalize_domain("https://Docs.Example.COM:8443/path").unwrap(),
            "docs.example.com"
        );
        assert_eq!(normalize_domain("Example.COM.").unwrap(), "example.com");
        assert_eq!(normalize_domain("127.0.0.1").unwrap(), "127.0.0.1");
        assert!(normalize_domain("").is_err());
        assert!(normalize_domain("*.example.com").is_err());
        assert!(normalize_domain("evil::scope").is_err());
    }

    #[test]
    fn domain_matching_enforces_exact_and_subdomain_boundaries() {
        assert!(domain_matches("example.com", "example.com"));
        assert!(domain_matches("api.example.com", "example.com"));
        assert!(domain_matches("a.b.example.com", "example.com"));
        assert!(!domain_matches("evil-example.com", "example.com"));
        assert!(!domain_matches("example.com.evil.org", "example.com"));
        assert!(domain_matches("127.0.0.1", "127.0.0.1"));
        assert!(!domain_matches("127.0.0.2", "127.0.0.1"));
    }

    #[test]
    fn read_only_guard_blocks_mutating_methods_bodies_and_foreign_domains() {
        assert!(enforce_read_only_guard(
            "GET",
            "https://docs.example.com/private",
            false,
            "example.com",
            "docs",
            true
        )
        .is_ok());
        assert!(enforce_read_only_guard(
            "HEAD",
            "https://example.com/health",
            false,
            "example.com",
            "docs",
            true
        )
        .is_ok());

        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            let err = enforce_read_only_guard(
                method,
                "https://docs.example.com/private",
                false,
                "example.com",
                "docs",
                true,
            )
            .unwrap_err();
            assert!(err.contains("\"blocked_by_policy\""), "{method}: {err}");
        }

        let body_err = enforce_read_only_guard(
            "GET",
            "https://docs.example.com/private",
            true,
            "example.com",
            "docs",
            true,
        )
        .unwrap_err();
        assert!(body_err.contains("\"blocked_by_policy\""), "{body_err}");

        let domain_err = enforce_read_only_guard(
            "GET",
            "https://attacker.invalid/steal",
            false,
            "example.com",
            "docs",
            true,
        )
        .unwrap_err();
        assert!(domain_err.contains("\"blocked_by_policy\""), "{domain_err}");
        assert!(domain_err.contains("attacker.invalid"), "{domain_err}");
    }

    #[test]
    fn redaction_strips_secrets_from_text_headers_and_json() {
        let auth = ResolvedVaultAuth {
            profile: "docs".into(),
            domain: "example.com".into(),
            kind: AuthCredentialKind::Bearer,
            read_only: true,
            headers: vec![("Authorization".into(), "Bearer tok-secret-9999".into())],
            persona: None,
            inherited: false,
            secrets: vec![
                "tok-secret-9999".into(),
                "Bearer tok-secret-9999".into(),
                "sess-cookie-7777".into(),
            ],
        };
        let text = "Echoed Bearer tok-secret-9999 and cookie sess-cookie-7777";
        let masked = auth.redact_text(text);
        assert!(!masked.contains("tok-secret-9999"));
        assert!(!masked.contains("sess-cookie-7777"));
        assert!(masked.contains(REDACTED_MARKER));

        let mut doc = json!({
            "headers": [
                ["Set-Cookie", "sid=new-secret"],
                ["Authorization", "Bearer tok-secret-9999"],
                ["X-Echo", "got tok-secret-9999"],
                ["Content-Type", "text/html"]
            ],
            "content": {
                "text": "Welcome tok-secret-9999",
                "markdown": "Welcome Bearer tok-secret-9999"
            }
        });
        auth.redact_json(&mut doc);
        let serialized = doc.to_string();
        assert!(!serialized.contains("tok-secret-9999"), "{serialized}");
        assert!(!serialized.contains("new-secret"), "{serialized}");
        assert!(serialized.contains("text/html"), "{serialized}");
    }

    #[test]
    #[ignore = "manual release micro-benchmark for Loop 3 Track L3-07"]
    fn bench_vault_hot_paths() {
        use std::hint::black_box;
        use std::time::Instant;

        // 1. domain_matches across 2,000 host/domain pairs x 200 iters
        let domain_pairs: Vec<(String, String)> = (0..2000)
            .map(|i| match i % 5 {
                0 => (
                    format!("Sub{i}.Docs.Example.COM."),
                    "example.com".to_owned(),
                ),
                1 => ("EXAMPLE.COM".to_owned(), "example.com".to_owned()),
                2 => (format!("evil-example-{i}.com"), "example.com".to_owned()),
                3 => ("127.0.0.1".to_owned(), "127.0.0.1".to_owned()),
                _ => (
                    format!("a.b.svc{i}.corp.example.org"),
                    "corp.example.org".to_owned(),
                ),
            })
            .collect();
        let t0 = Instant::now();
        let mut dm_hits: usize = 0;
        for _ in 0..200 {
            for (h, d) in &domain_pairs {
                if domain_matches(black_box(h), black_box(d)) {
                    dm_hits += 1;
                }
            }
        }
        let dm_us = t0.elapsed().as_micros();

        // 2. enforce_read_only_guard across 2,000 requests x 20 iters
        let urls: Vec<String> = (0..2000)
            .map(|i| format!("https://sub{}.docs.example.com/api/v1/item/{i}", i % 32))
            .collect();
        let t1 = Instant::now();
        let mut guard_ok: usize = 0;
        for _ in 0..20 {
            for u in &urls {
                if enforce_read_only_guard(
                    black_box("GET"),
                    black_box(u),
                    false,
                    black_box("example.com"),
                    "bench-profile",
                    true,
                )
                .is_ok()
                {
                    guard_ok += 1;
                }
            }
        }
        let guard_us = t1.elapsed().as_micros();

        // 3. VaultAuthPayload JSON roundtrip across 1,000 payloads x 10 iters
        let payloads: Vec<VaultAuthPayload> = (0..1000)
            .map(|i| VaultAuthPayload {
                version: 1,
                profile: format!("profile-{i}"),
                domain: format!("sub{}.example.com", i % 50),
                kind: AuthCredentialKind::Bundle,
                cookie: Some(format!("sid=secret_val_{i:06}; pref=compact; lang=ja")),
                bearer: Some(format!("tok_bearer_secret_{i:08}")),
                headers: vec![
                    ("X-API-Key".to_owned(), format!("apikey_{i:08}")),
                    ("X-Tenant".to_owned(), format!("tenant-{}", i % 10)),
                ],
                read_only: true,
                created_at_unix: 1_750_000_000 + i as u64,
                expires_at_unix: Some(1_950_000_000 + i as u64),
            })
            .collect();
        let t2 = Instant::now();
        let mut rt_bytes: usize = 0;
        for _ in 0..10 {
            for p in &payloads {
                let s = p.to_json_string().unwrap();
                let parsed = VaultAuthPayload::from_json_str(black_box(&s)).unwrap();
                rt_bytes += s.len() + parsed.headers.len();
            }
        }
        let rt_us = t2.elapsed().as_micros();

        // 4. ResolvedVaultAuth redaction across 500 response JSON documents with 20 secrets
        let secrets: Vec<String> = (0..20)
            .map(|i| format!("super_secret_token_value_{i:04}"))
            .collect();
        let auth = ResolvedVaultAuth {
            profile: "bench".into(),
            domain: "example.com".into(),
            kind: AuthCredentialKind::Bundle,
            read_only: true,
            headers: vec![],
            persona: None,
            inherited: false,
            secrets,
        };
        let mut header_rows: Vec<Value> = (0..40)
            .map(|i| json!([format!("X-Custom-Header-{i}"), format!("normal-value-{i}")]))
            .collect();
        header_rows.push(json!(["Set-Cookie", "sid=super_secret_token_value_0003"]));
        header_rows.push(json!([
            "Authorization",
            "Bearer super_secret_token_value_0007"
        ]));
        header_rows.push(json!([
            "X-Echo",
            "echoed super_secret_token_value_0011 here"
        ]));
        let template_doc = json!({
            "status": 200,
            "url": "https://docs.example.com/private/dashboard",
            "headers": header_rows,
            "content": {
                "title": "Dashboard Overview",
                "text": "Welcome to the internal docs portal. No leaks in most paragraphs, except super_secret_token_value_0015 once.",
                "items": (0..30).map(|i| format!("Row {i}: standard non-secret metadata value for benchmarking")).collect::<Vec<_>>()
            }
        });
        let t3 = Instant::now();
        let mut redact_len: usize = 0;
        for _ in 0..500 {
            let mut doc = template_doc.clone();
            auth.redact_json(&mut doc);
            redact_len += black_box(doc["content"]["text"].as_str().unwrap().len());
        }
        let redact_us = t3.elapsed().as_micros();

        println!(
            "BENCH_VAULT domain_matches_us={dm_us} hits={dm_hits} | guard_us={guard_us} ok={guard_ok} | payload_rt_us={rt_us} bytes={rt_bytes} | redact_json_us={redact_us} len={redact_len}"
        );
    }
}
