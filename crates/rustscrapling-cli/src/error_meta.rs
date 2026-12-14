//! Structured CLI error recovery metadata and exit code contract (#245).
//!
//! Enriches every `schema_version: 1` CLI error JSON envelope emitted on stderr
//! with:
//! - `error.retryable: bool`
//! - `error.suggested_action: String` (short canonical enum label)
//! - `error.suggested_command: String` (optional; emitted only when a safe,
//!   secret-free next command can be built from a target URL/domain or state)
//!
//! Exit code contract (uniform across all subcommands):
//! - `0`: success
//! - `1`: other uncategorized error
//! - `2`: invalid arguments, configuration, or request
//! - `3`: retryable transient failure (timeout, rate limit, DNS, reset, EOF, proxy, auth lock)
//! - `4`: blocked, WAF challenge, or source/policy refusal
//! - `5`: authentication or login required
//! - `6`: empty body, thin content, needs rendering, or render failed

use std::ffi::OsString;
use std::process::ExitCode;

use serde_json::{json, Map, Value};
use url::Url;

/// Canonical exit codes returned by `rustscrapling` / `rscr`.
pub const EXIT_OTHER: u8 = 1;
pub const EXIT_INVALID_ARGS: u8 = 2;
pub const EXIT_TRANSIENT: u8 = 3;
pub const EXIT_BLOCKED: u8 = 4;
pub const EXIT_AUTH_REQUIRED: u8 = 5;
pub const EXIT_CONTENT_INSUFFICIENT: u8 = 6;

const CANONICAL_BIN: &str = "rustscrapling";
const SHORT_BIN: &str = "rscr";

const KNOWN_SUBCOMMANDS: &[&str] = &[
    "auto",
    "get",
    "fetch",
    "stealth",
    "post",
    "put",
    "delete",
    "md",
    "extract",
    "scrape",
    "select",
    "similar",
    "relocate",
    "selector-gen",
    "research",
    "brain",
    "verify",
    "map",
    "dossier",
    "ledger",
    "crawl",
    "replay",
    "media",
    "social",
    "official",
    "auth",
    "daemon",
    "session",
    "network",
    "learning",
    "mcp",
    "skills",
    "shell",
    "plugin",
    "vault",
    "adapter",
    "app",
    "install",
    "doctor",
    "persona",
    "x",
];

/// CLI flags that consume the following argv token as their value.
/// Used solely to skip flag values (such as `--proxy` URLs or `-H` headers)
/// when locating the positional target URL for `suggested_command`.
const VALUE_TAKING_FLAGS: &[&str] = &[
    "--accept-language",
    "--account",
    "--allow-internal-host",
    "--allowed-host",
    "--audit-log",
    "--auth-token",
    "--ca-bundle",
    "--cdp-url",
    "--chrome-path",
    "--cookie",
    "--cookies",
    "--css",
    "--css-selector",
    "--data",
    "--db",
    "--dir",
    "--executable-path",
    "--file",
    "--format",
    "--geoip-db",
    "--header",
    "--headers",
    "--host",
    "--id",
    "--impersonate",
    "--init-script",
    "--json",
    "--locale",
    "--loglevel",
    "--max-chars",
    "--min-confidence",
    "--obscura-path",
    "--only-main-content",
    "--out",
    "--output",
    "--params",
    "--parser",
    "--password-store",
    "--platform",
    "--port",
    "--profile",
    "--provider-url",
    "--proxy",
    "--query",
    "--regex",
    "--retries",
    "--name",
    "--section",
    "--selector",
    "--session",
    "--session-id",
    "--sha256",
    "--since",
    "--state-dir",
    "--store",
    "--target",
    "--text",
    "--timeout",
    "--timezone",
    "--url",
    "--vault",
    "--vault-profile",
    "--version",
    "--via",
    "--wait",
    "--wait-selector",
    "--warc",
    "--xpath",
    "-H",
    "-L",
    "-P",
    "-c",
    "-d",
    "-j",
    "-o",
    "-p",
    "-s",
];

const SENSITIVE_QUERY_TOKENS: &[&str] = &[
    "apikey",
    "auth",
    "authorization",
    "bearer",
    "cookie",
    "cookies",
    "credential",
    "credentials",
    "creds",
    "csrf",
    "jsessionid",
    "jwt",
    "key",
    "nonce",
    "oauth",
    "otp",
    "pass",
    "passwd",
    "password",
    "pat",
    "phpsessid",
    "pin",
    "private",
    "pwd",
    "sas",
    "secret",
    "session",
    "sessionid",
    "sid",
    "sig",
    "signature",
    "ssn",
    "token",
    "xauth",
    "xsrf",
];

const SENSITIVE_QUERY_SUBSTRINGS: &[&str] = &[
    "accesskey",
    "apikey",
    "bearer",
    "cookie",
    "credential",
    "passwd",
    "password",
    "privatekey",
    "secret",
    "session",
    "signature",
    "token",
];

const SENSITIVE_VALUE_PREFIXES_CI: &[&str] = &["bearer ", "basic ", "digest ", "token "];

const SENSITIVE_VALUE_PREFIXES_EXACT: &[&str] = &[
    "AIza",
    "AKIA",
    "ASIA",
    "gho_",
    "ghp_",
    "ghr_",
    "ghs_",
    "ghu_",
    "github_pat_",
    "glpat-",
    "hf_",
    "npm_",
    "pk_live_",
    "pypi-",
    "rk_live_",
    "sk-",
    "sk_live_",
    "sk_test_",
    "sq0atp-",
    "sq0csp-",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
];

#[derive(Debug, Default)]
struct InvocationContext {
    subcommand: Option<String>,
    unknown_subcommand: Option<String>,
    nested_subcommand: Option<String>,
    target_url: Option<String>,
    timeout_secs: Option<u64>,
}

impl InvocationContext {
    fn from_raw_args(raw_args: &[OsString]) -> Self {
        let mut ctx = Self::default();
        let Some(first) = raw_args.get(1).and_then(|s| s.to_str()) else {
            return ctx;
        };

        let start_idx = if looks_like_http_url(first) {
            ctx.subcommand = Some("auto".to_owned());
            ctx.target_url = Some(first.to_owned());
            2
        } else {
            if KNOWN_SUBCOMMANDS.contains(&first) {
                ctx.subcommand = Some(first.to_owned());
            } else if !first.starts_with('-') {
                ctx.unknown_subcommand = Some(first.to_owned());
            }
            if first == "extract" {
                if let Some(nested) = raw_args
                    .get(2)
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.starts_with('-'))
                {
                    if looks_like_http_url(nested) {
                        ctx.target_url = Some(nested.to_owned());
                    } else {
                        ctx.nested_subcommand = Some(nested.to_owned());
                    }
                    3
                } else {
                    2
                }
            } else {
                2
            }
        };

        let is_extract = ctx.subcommand.as_deref() == Some("extract");
        let accept_url_positional = ctx.unknown_subcommand.is_some()
            || matches!(
                ctx.subcommand.as_deref(),
                Some(
                    "auto"
                        | "get"
                        | "fetch"
                        | "stealth"
                        | "post"
                        | "put"
                        | "delete"
                        | "md"
                        | "scrape"
                        | "extract"
                )
            );

        let mut i = start_idx;
        let mut after_double_dash = false;
        while i < raw_args.len() {
            let Some(arg) = raw_args[i].to_str() else {
                i += 1;
                continue;
            };
            if !after_double_dash && arg == "--" {
                after_double_dash = true;
                i += 1;
                continue;
            }
            if !after_double_dash {
                if arg == "--timeout" {
                    if !is_extract {
                        if let Some(val) = raw_args.get(i + 1).and_then(|s| s.to_str()) {
                            ctx.timeout_secs = val.parse::<u64>().ok();
                        }
                    }
                    i += 2;
                    continue;
                }
                if let Some(val) = arg.strip_prefix("--timeout=") {
                    if !is_extract {
                        ctx.timeout_secs = val.parse::<u64>().ok();
                    }
                    i += 1;
                    continue;
                }
                if VALUE_TAKING_FLAGS.contains(&arg) {
                    i += 2;
                    continue;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
            }

            if accept_url_positional && ctx.target_url.is_none() && looks_like_http_url(arg) {
                ctx.target_url = Some(arg.to_owned());
            }
            i += 1;
        }
        ctx
    }

    fn is_http_only_command(&self) -> bool {
        match self.subcommand.as_deref() {
            Some("get" | "post" | "put" | "delete" | "md" | "scrape") => true,
            Some("extract") => matches!(
                self.nested_subcommand.as_deref(),
                Some("get" | "post" | "put" | "delete")
            ),
            _ => false,
        }
    }

    fn is_browser_command(&self) -> bool {
        match self.subcommand.as_deref() {
            Some("fetch" | "stealth") => true,
            Some("extract") => matches!(
                self.nested_subcommand.as_deref(),
                Some("fetch" | "stealthy-fetch")
            ),
            _ => false,
        }
    }

    fn is_mutating_command(&self) -> bool {
        match self.subcommand.as_deref() {
            Some("post" | "put" | "delete") => true,
            Some("extract") => matches!(
                self.nested_subcommand.as_deref(),
                Some("post" | "put" | "delete")
            ),
            _ => false,
        }
    }

    /// Read-only command name suitable for `--timeout`, `--retries`, `--direct`,
    /// and `--profile low-load` suggestions. Returns `None` for mutating HTTP
    /// methods (`post`, `put`, `delete`) to avoid suggesting body-less retries.
    fn safe_retry_command(&self) -> Option<&'static str> {
        if self.is_mutating_command() {
            return None;
        }
        match self.subcommand.as_deref() {
            Some("get") => Some("get"),
            Some("fetch") => Some("fetch"),
            Some("stealth") => Some("stealth"),
            Some("md") => Some("md"),
            Some("auto" | "scrape" | "extract") | None => Some("auto"),
            Some(_) => None,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RecoveryMeta {
    pub exit_code: u8,
    pub retryable: bool,
    pub suggested_action: &'static str,
    pub suggested_command: Option<String>,
    pub recovery_command: Option<String>,
    pub human_hint: Option<String>,
}

fn looks_like_http_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// Static exit code mapping for an `error.kind` label.
pub fn exit_code_for_kind(kind: &str) -> u8 {
    match kind {
        "invalid_request" | "invalid_arguments" | "invalid_url" => EXIT_INVALID_ARGS,
        "timeout"
        | "stage_timeout"
        | "rate_limited"
        | "dns"
        | "connection_reset"
        | "unexpected_eof"
        | "proxy"
        | "auth_busy"
        | "transport"
        | "x_backend_unavailable" => EXIT_TRANSIENT,
        "source_refused" | "blocked" | "blocked_by_policy" | "bot_wall" | "cert_pinned" => {
            EXIT_BLOCKED
        }
        "login_required"
        | "login_wall"
        | "auth_required"
        | "auth_consent_required"
        | "auth_scope" => EXIT_AUTH_REQUIRED,
        "empty"
        | "needs_rendering"
        | "render_failed"
        | "thin"
        | "soft_404"
        | "adapter_broken"
        | "app_adapter_broken"
        | "app_endpoint_gone"
        | "app_upgrade_required"
        | "app_schema_drift" => EXIT_CONTENT_INSUFFICIENT,
        _ => EXIT_OTHER,
    }
}

/// Default `(exit_code, retryable, suggested_action)` for a static `error.kind`
/// label (also shared with `--help-json` so runtime and schema never drift).
fn base_meta_for_kind(kind: &str) -> (u8, bool, &'static str) {
    let code = exit_code_for_kind(kind);
    match kind {
        "invalid_request" | "invalid_arguments" | "invalid_url" => (code, false, "fix_arguments"),
        "timeout" | "stage_timeout" => (code, true, "increase_timeout"),
        "rate_limited" => (code, true, "wait_retry_after"),
        "dns" | "connection_reset" | "unexpected_eof" | "auth_busy" => (code, true, "retry"),
        "proxy" => (code, true, "check_proxy"),
        "x_backend_unavailable" => (code, true, "check_x_backends"),
        "bot_wall" => (code, false, "escalate_browser"),
        "source_refused" | "blocked" | "blocked_by_policy" => (code, false, "respect_block"),
        "login_required"
        | "login_wall"
        | "auth_required"
        | "auth_consent_required"
        | "auth_scope" => (code, false, "auth_add"),
        "empty" | "needs_rendering" | "thin" => (code, false, "escalate_browser"),
        "soft_404" | "render_failed" => (code, true, "escalate_browser"),
        "unavailable"
        | "browser_missing"
        | "browser_unavailable"
        | "browser_sandbox_unavailable"
        | "browser" => (code, false, "install_browser"),
        "transport" => (code, true, "retry"),
        "not_running" => (code, false, "start_daemon"),
        "unsupported" => (code, false, "fix_arguments"),
        _ => (code, false, "inspect_input"),
    }
}

/// Classify a plain-text (non-JSON) CLI error returned by `run()`.
pub fn classify_plain_error(message: &str) -> (&'static str, &'static str) {
    if message.starts_with("auth_required: ") {
        (
            "auth_required",
            "Run `rustscrapling auth add <domain>` to grant domain access",
        )
    } else if message.starts_with("auth_consent_required: ") {
        (
            "auth_consent_required",
            "Run `rustscrapling auth add <domain>` interactively to confirm account selection",
        )
    } else if message.starts_with("auth_scope: ") {
        (
            "auth_scope",
            "Grant the target domain with `rustscrapling auth add <domain>` and use GET/HEAD",
        )
    } else if message.starts_with("auth_busy: ") {
        (
            "auth_busy",
            "Close the active browser or daemon session using this auth profile and retry",
        )
    } else if message.starts_with("auth_store: ") {
        (
            "auth_store",
            "Check the auth store directory, OS keyring, or pass --allow-plain-store",
        )
    } else if message.starts_with("invalid_request: ") {
        (
            "invalid_request",
            "Check the requested URL or domain and try again",
        )
    } else if message.starts_with("Chrome for Testing is not installed") {
        (
            "browser_unavailable",
            "Run `rustscrapling install chrome` or pass --executable-path",
        )
    } else if message.starts_with("reading ") || message.starts_with("writing ") {
        (
            "io",
            "Check the input and output file paths and permissions",
        )
    } else if message.starts_with("opening storage")
        || message.starts_with("retrieving from storage")
        || message.starts_with("saving to storage")
    {
        ("storage", "Check the SQLite file and its permissions")
    } else if message.starts_with("no element saved") || message == "reference element not found" {
        (
            "not_found",
            "Check the selector or save an element with --id and --auto-save",
        )
    } else if message.starts_with("invalid regex")
        || message.starts_with("unknown parser")
        || message.contains("parse")
    {
        (
            "parse",
            "Check the input HTML, selector, and parser setting",
        )
    } else if message.starts_with("URL targets arrive") {
        (
            "unsupported",
            "Use a local HTML file until HTTP fetching is available",
        )
    } else {
        (
            "invalid_arguments",
            "Check arguments and input data; see --help",
        )
    }
}

fn is_sensitive_query_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower == "code" {
        return true;
    }
    if SENSITIVE_QUERY_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return true;
    }
    lower
        .split(['_', '-', '.', '[', ']'])
        .filter(|tok| !tok.is_empty())
        .any(|tok| SENSITIVE_QUERY_TOKENS.contains(&tok))
}

fn looks_like_jwt(value: &str) -> bool {
    if !value.starts_with("eyJ") || value.len() < 20 {
        return false;
    }
    let mut parts = value.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    !a.is_empty()
        && !b.is_empty()
        && !c.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn is_sensitive_value(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if SENSITIVE_VALUE_PREFIXES_CI
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    if SENSITIVE_VALUE_PREFIXES_EXACT
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
    {
        return true;
    }
    looks_like_jwt(trimmed)
}

/// Sanitize an `http://` or `https://` URL before placing it inside
/// `suggested_command`.
///
/// Strips userinfo (`user:pass@`), URL fragments (`#...`), and query parameters
/// whose names or values look like tokens, API keys, cookies, sessions, or
/// passwords. Refuses non-HTTP schemes, control characters, and paths with
/// embedded JWT/token segments.
pub fn sanitize_url(raw: &str) -> Option<String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let mut parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str()?;
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_fragment(None);

    if let Some(segments) = parsed.path_segments() {
        for seg in segments {
            if is_sensitive_value(seg) {
                return None;
            }
        }
    }

    let safe_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, v)| !is_sensitive_query_key(k) && !is_sensitive_value(v))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if safe_pairs.is_empty() {
        parsed.set_query(None);
    } else {
        parsed.query_pairs_mut().clear().extend_pairs(safe_pairs);
    }
    Some(parsed.into())
}

fn extract_safe_host(raw: &str) -> Option<String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Format an argument for a shell-safe command suggestion.
fn shell_token(arg: &str) -> String {
    let bare_safe = !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'));
    if bare_safe {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn bumped_timeout_secs_for(subcommand: Option<&str>, current: Option<u64>) -> u64 {
    match current {
        None => match subcommand {
            Some("auto" | "get" | "fetch" | "stealth") => 60,
            _ => 30,
        },
        Some(0..=15) => 30,
        Some(s) if s < 60 => s.saturating_mul(2).min(120),
        Some(s) => s.saturating_add(60).min(600),
    }
}

fn attempts_include_browser(error_obj: &Map<String, Value>) -> bool {
    error_obj
        .get("attempts")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter().any(|item| {
                item.get("tier")
                    .and_then(Value::as_str)
                    .is_some_and(|tier| {
                        matches!(
                            tier.to_ascii_lowercase().as_str(),
                            "browser" | "obscura" | "chrome" | "stealth" | "cdp"
                        )
                    })
            })
        })
}

fn is_proxy_transport(message: &str, hint: &str) -> bool {
    let m = message.to_ascii_lowercase();
    let h = hint.to_ascii_lowercase();
    m.contains("proxy") || h.contains("proxy")
}

fn is_redirect_loop(message: &str, hint: &str) -> bool {
    let m = message.to_ascii_lowercase();
    let h = hint.to_ascii_lowercase();
    m.contains("too many redirects")
        || m.contains("err_too_many_redirects")
        || m.contains("redirect loop")
        || h.contains("redirect loop")
}

fn canonical_root_for_redirect(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none() {
        return None;
    }
    parsed.set_path("/");
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

fn extract_suggested_command(ctx: &InvocationContext, safe_url: Option<&str>) -> String {
    const EXTRACT_SUBCOMMANDS: &[&str] = &["get", "post", "put", "delete", "fetch"];
    let sub = ctx
        .nested_subcommand
        .as_deref()
        .filter(|s| EXTRACT_SUBCOMMANDS.contains(s))
        .unwrap_or("get");
    match safe_url {
        Some(url) => format!(
            "{CANONICAL_BIN} extract {sub} {} <OUTPUT_FILE>",
            shell_token(url)
        ),
        None => format!("{CANONICAL_BIN} extract {sub} <URL> <OUTPUT_FILE>"),
    }
}

fn to_short_recovery_command(cmd: &str) -> String {
    if let Some(rest) = cmd.strip_prefix("rustscrapling ") {
        format!("{SHORT_BIN} {rest}")
    } else if let Some((prefix, rest)) = cmd.split_once(" && rustscrapling ") {
        format!("{prefix} && {SHORT_BIN} {rest}")
    } else {
        cmd.to_owned()
    }
}

fn build_human_hint(
    kind: &str,
    hint: &str,
    recovery_command: Option<&str>,
    typo_suggestion: Option<(&str, &str)>,
) -> String {
    if let Some((typo, matched)) = typo_suggestion {
        return match recovery_command {
            Some(cmd) => {
                format!("Unknown subcommand `{typo}` — did you mean `{matched}`? Run: {cmd}")
            }
            None => format!("Unknown subcommand `{typo}` — did you mean `{matched}`?"),
        };
    }
    let summary = match kind {
        "bot_wall" => "Bot-wall challenge detected — escalate to browser rendering",
        "soft_404" => "Soft-404 / thin placeholder detected — retry with browser rendering",
        "timeout" | "stage_timeout" => "Request timed out — retry with a longer timeout budget",
        "browser_missing" | "browser_unavailable" | "unavailable" => {
            "Browser engine not installed — install the managed browser runtime"
        }
        "x_backend_unavailable" => "X/Twitter backend unavailable — probe configured backends",
        "rate_limited" => "Rate limited by origin — back off or switch to low-load profile",
        "auth_required"
        | "login_required"
        | "login_wall"
        | "auth_consent_required"
        | "auth_scope" => "Authentication required — authorize this domain in your local vault",
        "invalid_url" => "Invalid URL — provide a valid http:// or https:// target",
        _ if !hint.trim().is_empty() => hint.trim(),
        _ => "Inspect the error details and retry",
    };
    match recovery_command {
        Some(cmd) => format!("{summary}. Try: {cmd}"),
        None => summary.to_owned(),
    }
}

fn resolve_meta(error_obj: &Map<String, Value>, ctx: &InvocationContext) -> RecoveryMeta {
    let kind = error_obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let message = error_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("");
    let hint = error_obj.get("hint").and_then(Value::as_str).unwrap_or("");
    let status = error_obj
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok());
    let retry_after_s = error_obj.get("retry_after_s").and_then(Value::as_u64);
    let final_url = error_obj.get("final_url").and_then(Value::as_str);

    // Prefer the CLI's target URL over redirected `final_url` (e.g. an SSO
    // login redirect should still grant the target domain in `auth add`).
    let raw_target = ctx.target_url.as_deref().or(final_url);
    let safe_url = raw_target.and_then(sanitize_url);
    let safe_host = raw_target
        .and_then(extract_safe_host)
        .or_else(|| final_url.and_then(extract_safe_host));
    let browser_already_tried = ctx.is_browser_command() || attempts_include_browser(error_obj);
    let retry_cmd = ctx.safe_retry_command();
    let bumped = bumped_timeout_secs_for(ctx.subcommand.as_deref(), ctx.timeout_secs);
    let recovery_timeout = ctx
        .timeout_secs
        .map(|s| bumped_timeout_secs_for(ctx.subcommand.as_deref(), Some(s)))
        .unwrap_or(30);

    let (mut exit_code, mut retryable, mut suggested_action) = base_meta_for_kind(kind);

    let typo_suggestion: Option<(&str, &str)> = if matches!(
        kind,
        "invalid_request" | "invalid_arguments" | "invalid_url"
    ) {
        ctx.unknown_subcommand
            .as_deref()
            .and_then(|typo| crate::ai_ergonomics::did_you_mean_subcommand(typo).map(|m| (typo, m)))
    } else {
        None
    };

    let suggested_command = match kind {
        "invalid_request" | "invalid_arguments" | "invalid_url" => {
            if ctx.subcommand.as_deref() == Some("extract") {
                Some(extract_suggested_command(ctx, safe_url.as_deref()))
            } else if let Some((_, matched)) = typo_suggestion {
                Some(match safe_url.as_deref() {
                    Some(url) => format!("{CANONICAL_BIN} {matched} {}", shell_token(url)),
                    None => format!("{CANONICAL_BIN} {matched} --help"),
                })
            } else {
                ctx.subcommand
                    .as_deref()
                    .filter(|sub| KNOWN_SUBCOMMANDS.contains(sub))
                    .map(|sub| format!("{CANONICAL_BIN} {sub} --help"))
            }
        }

        "timeout" | "stage_timeout" => {
            if ctx.subcommand.as_deref() == Some("daemon") {
                Some(format!("{CANONICAL_BIN} daemon status"))
            } else {
                retry_cmd.zip(safe_url.as_deref()).map(|(cmd, url)| {
                    format!(
                        "{CANONICAL_BIN} {cmd} {} --timeout {bumped}",
                        shell_token(url)
                    )
                })
            }
        }

        "rate_limited" => retry_cmd.zip(safe_url.as_deref()).map(|(cmd, url)| {
            let quoted = shell_token(url);
            match retry_after_s {
                Some(secs) if secs > 0 => {
                    format!("sleep {secs} && {CANONICAL_BIN} {cmd} {quoted}")
                }
                _ => format!("{CANONICAL_BIN} {cmd} {quoted} --profile low-load"),
            }
        }),

        "dns" | "connection_reset" | "unexpected_eof" => retry_cmd
            .zip(safe_url.as_deref())
            .map(|(cmd, url)| format!("{CANONICAL_BIN} {cmd} {} --retries 2", shell_token(url))),

        "proxy" => retry_cmd
            .zip(safe_url.as_deref())
            .map(|(cmd, url)| format!("{CANONICAL_BIN} {cmd} {} --direct", shell_token(url))),

        "x_backend_unavailable" => Some(format!("{CANONICAL_BIN} x doctor --probe")),

        "transport" => {
            if is_redirect_loop(message, hint) {
                retryable = false;
                suggested_action = "check_redirects";
                safe_url.as_deref().map(|url| {
                    if let Some(root) = canonical_root_for_redirect(url) {
                        let cmd = retry_cmd.unwrap_or("auto");
                        format!("{CANONICAL_BIN} {cmd} {}", shell_token(&root))
                    } else {
                        format!("{CANONICAL_BIN} get {} --no-redirects", shell_token(url))
                    }
                })
            } else if is_proxy_transport(message, hint) {
                exit_code = EXIT_TRANSIENT;
                suggested_action = "check_proxy";
                retry_cmd.zip(safe_url.as_deref()).map(|(cmd, url)| {
                    format!("{CANONICAL_BIN} {cmd} {} --direct", shell_token(url))
                })
            } else {
                retry_cmd.zip(safe_url.as_deref()).map(|(cmd, url)| {
                    format!("{CANONICAL_BIN} {cmd} {} --retries 2", shell_token(url))
                })
            }
        }

        "auth_busy" => Some(format!("{CANONICAL_BIN} auth status")),

        "bot_wall" => {
            if ctx.is_mutating_command() {
                None
            } else if browser_already_tried {
                suggested_action = "use_stealth";
                safe_url
                    .as_deref()
                    .map(|url| format!("{CANONICAL_BIN} stealth {}", shell_token(url)))
            } else {
                suggested_action = "escalate_browser";
                safe_url
                    .as_deref()
                    .map(|url| format!("{CANONICAL_BIN} fetch {}", shell_token(url)))
            }
        }

        "soft_404" => {
            if ctx.is_mutating_command() {
                None
            } else if browser_already_tried {
                suggested_action = "increase_timeout";
                safe_url.as_deref().map(|url| {
                    format!(
                        "{CANONICAL_BIN} auto {} --timeout {recovery_timeout}",
                        shell_token(url)
                    )
                })
            } else {
                suggested_action = "escalate_browser";
                safe_url
                    .as_deref()
                    .map(|url| format!("{CANONICAL_BIN} fetch {}", shell_token(url)))
            }
        }

        "source_refused" | "blocked" => {
            if ctx.is_http_only_command() && !browser_already_tried && !ctx.is_mutating_command() {
                suggested_action = "escalate_browser";
                safe_url
                    .as_deref()
                    .map(|url| format!("{CANONICAL_BIN} auto {}", shell_token(url)))
            } else {
                suggested_action = "respect_block";
                None
            }
        }

        "blocked_by_policy" => None,

        "login_required"
        | "login_wall"
        | "auth_required"
        | "auth_consent_required"
        | "auth_scope" => safe_host
            .as_deref()
            .map(|host| format!("{CANONICAL_BIN} auth add {}", shell_token(host))),

        "empty" | "thin" => {
            if browser_already_tried {
                suggested_action = "inspect_input";
                None
            } else if ctx.is_mutating_command() {
                None
            } else {
                safe_url
                    .as_deref()
                    .map(|url| format!("{CANONICAL_BIN} fetch {}", shell_token(url)))
            }
        }

        "needs_rendering" => {
            if ctx.is_mutating_command() {
                None
            } else {
                safe_url
                    .as_deref()
                    .map(|url| format!("{CANONICAL_BIN} fetch {}", shell_token(url)))
            }
        }

        "render_failed" => {
            let next_cmd = match ctx.subcommand.as_deref() {
                Some("stealth") => {
                    suggested_action = "retry";
                    "stealth"
                }
                Some("fetch") => {
                    suggested_action = "retry";
                    "stealth"
                }
                _ => "fetch",
            };
            if ctx.is_mutating_command() {
                None
            } else {
                safe_url.as_deref().map(|url| {
                    format!(
                        "{CANONICAL_BIN} {next_cmd} {} --timeout {bumped}",
                        shell_token(url)
                    )
                })
            }
        }

        "browser_missing" => {
            if message.to_ascii_lowercase().contains("chrome") {
                Some(format!("{CANONICAL_BIN} install chrome"))
            } else {
                Some(format!("{CANONICAL_BIN} install obscura"))
            }
        }

        "unavailable" | "browser_unavailable" => {
            if message.to_ascii_lowercase().contains("chrome") {
                Some(format!("{CANONICAL_BIN} install chrome"))
            } else {
                Some(format!("{CANONICAL_BIN} install all"))
            }
        }

        "browser_sandbox_unavailable" | "browser" => Some(format!("{CANONICAL_BIN} doctor")),

        "source_http" | "http_status" => {
            let transient_status = status.is_some_and(|s| matches!(s, 408 | 429 | 500..=599));
            if transient_status {
                retryable = true;
                suggested_action = "retry";
                retry_cmd.zip(safe_url.as_deref()).map(|(cmd, url)| {
                    format!("{CANONICAL_BIN} {cmd} {} --retries 2", shell_token(url))
                })
            } else {
                None
            }
        }

        "not_running" => Some(format!("{CANONICAL_BIN} daemon start")),
        "already_running" | "stale_state" => Some(format!("{CANONICAL_BIN} daemon status")),
        _ => None,
    };

    let recovery_command = match kind {
        "timeout" | "stage_timeout" => {
            if ctx.subcommand.as_deref() == Some("daemon") {
                Some(format!("{SHORT_BIN} daemon status"))
            } else {
                retry_cmd.zip(safe_url.as_deref()).map(|(cmd, url)| {
                    format!(
                        "{SHORT_BIN} {cmd} {} --timeout {recovery_timeout}",
                        shell_token(url)
                    )
                })
            }
        }
        "browser_missing" => {
            if message.to_ascii_lowercase().contains("chrome") {
                Some(format!("{SHORT_BIN} install chrome"))
            } else {
                Some(format!("{SHORT_BIN} install obscura"))
            }
        }
        "x_backend_unavailable" => Some(format!("{SHORT_BIN} x doctor --probe")),
        "invalid_url" => {
            if let Some(cmd) = suggested_command.as_deref() {
                Some(to_short_recovery_command(cmd))
            } else {
                Some(format!("{SHORT_BIN} auto --help"))
            }
        }
        "auth_required"
        | "login_required"
        | "login_wall"
        | "auth_consent_required"
        | "auth_scope" => match safe_host.as_deref() {
            Some(host) => Some(format!("{SHORT_BIN} auth add {}", shell_token(host))),
            None => Some(format!("{SHORT_BIN} auth status")),
        },
        _ => suggested_command.as_deref().map(to_short_recovery_command),
    };

    let human_hint = Some(build_human_hint(
        kind,
        hint,
        recovery_command.as_deref(),
        typo_suggestion,
    ));

    RecoveryMeta {
        exit_code,
        retryable,
        suggested_action,
        suggested_command,
        recovery_command,
        human_hint,
    }
}

/// Format a concise, human-scannable stderr hint from a structured CLI error
/// JSON envelope. Respects `use_color` so piped output stays 100% ANSI-free.
#[allow(dead_code)]
pub fn format_human_stderr_hint(error_envelope: &Value, use_color: bool) -> Option<String> {
    let err = error_envelope.get("error")?.as_object()?;
    let kind = err.get("kind").and_then(Value::as_str).unwrap_or("error");
    let human_hint = err
        .get("human_hint")
        .and_then(Value::as_str)
        .or_else(|| err.get("hint").and_then(Value::as_str))?;
    let recovery = err.get("recovery_command").and_then(Value::as_str);

    let badge = crate::ai_ergonomics::style_red(&format!("error[{kind}]"), use_color);
    let mut out = format!("{badge}: {human_hint}");
    if let Some(cmd) = recovery {
        if !human_hint.contains(cmd) {
            let label = crate::ai_ergonomics::style_dim("try:", use_color);
            let styled_cmd = crate::ai_ergonomics::style_cyan(cmd, use_color);
            out.push_str(&format!("\n  {label} {styled_cmd}"));
        }
    }
    Some(out)
}

/// Format any CLI error (`Err(e)` from `run()`) into a `schema_version: 1` JSON
/// string enriched with `retryable`, `suggested_action`, and optional
/// `suggested_command`, `recovery_command`, and `human_hint`, returning the
/// matching process [`ExitCode`].
///
/// Preserves every existing field on pre-encoded typed error envelopes (`kind`,
/// `message`, `hint`, `status`, `final_url`, `attempts`, `deadline`,
/// `retry_after_s`, `waf_vendor`, etc.).
pub fn format_cli_error(raw_error: &str, raw_args: &[OsString]) -> (String, ExitCode) {
    let ctx = InvocationContext::from_raw_args(raw_args);
    let mut doc = match serde_json::from_str::<Value>(raw_error) {
        Ok(value) if value.get("error").is_some_and(Value::is_object) => value,
        _ => {
            let (kind, hint) = classify_plain_error(raw_error);
            json!({
                "schema_version": 1,
                "error": {
                    "kind": kind,
                    "message": raw_error,
                    "hint": hint,
                }
            })
        }
    };

    if let Some(root) = doc.as_object_mut() {
        root.entry("schema_version").or_insert_with(|| json!(1));
    }

    let meta = doc
        .get("error")
        .and_then(Value::as_object)
        .map(|obj| resolve_meta(obj, &ctx))
        .unwrap_or(RecoveryMeta {
            exit_code: EXIT_OTHER,
            retryable: false,
            suggested_action: "inspect_input",
            suggested_command: None,
            recovery_command: None,
            human_hint: None,
        });

    if let Some(err_obj) = doc.get_mut("error").and_then(Value::as_object_mut) {
        err_obj
            .entry("retryable")
            .or_insert_with(|| json!(meta.retryable));
        err_obj
            .entry("suggested_action")
            .or_insert_with(|| json!(meta.suggested_action));
        if err_obj.get("suggested_command").is_none() {
            if let Some(cmd) = meta.suggested_command {
                err_obj.insert("suggested_command".to_owned(), json!(cmd));
            }
        }
        if err_obj.get("recovery_command").is_none() {
            if let Some(cmd) = meta.recovery_command {
                err_obj.insert("recovery_command".to_owned(), json!(cmd));
            }
        }
        if err_obj.get("human_hint").is_none() {
            if let Some(hint) = meta.human_hint {
                err_obj.insert("human_hint".to_owned(), json!(hint));
            }
        }
    }

    (doc.to_string(), ExitCode::from(meta.exit_code))
}

/// Machine-readable exit code table exported in `--help-json`.
pub fn exit_codes_catalog() -> Value {
    json!([
        {"code": 0, "name": "ok", "description": "Success"},
        {"code": EXIT_OTHER, "name": "error", "description": "Other uncategorized error"},
        {"code": EXIT_INVALID_ARGS, "name": "invalid_arguments", "description": "Invalid CLI arguments, configuration, or request"},
        {"code": EXIT_TRANSIENT, "name": "transient", "description": "Retryable transient failure (timeout, rate limit, DNS, connection reset, EOF, proxy, auth lock)"},
        {"code": EXIT_BLOCKED, "name": "blocked", "description": "Blocked, WAF challenge, or source/policy refusal"},
        {"code": EXIT_AUTH_REQUIRED, "name": "auth_required", "description": "Authentication or login required"},
        {"code": EXIT_CONTENT_INSUFFICIENT, "name": "content_insufficient", "description": "Empty body, thin content, needs rendering, or render failed"}
    ])
}

/// Machine-readable error kind catalog exported in `--help-json`, derived from
/// the exact same rules as runtime stderr enrichment.
pub fn error_kinds_catalog() -> Value {
    const KINDS: &[&str] = &[
        "invalid_request",
        "invalid_arguments",
        "invalid_url",
        "stage_timeout",
        "timeout",
        "rate_limited",
        "source_refused",
        "blocked",
        "blocked_by_policy",
        "bot_wall",
        "login_required",
        "login_wall",
        "auth_required",
        "auth_consent_required",
        "auth_scope",
        "auth_busy",
        "auth_store",
        "empty",
        "needs_rendering",
        "thin",
        "soft_404",
        "render_failed",
        "unavailable",
        "browser_missing",
        "browser_unavailable",
        "browser_sandbox_unavailable",
        "browser",
        "x_backend_unavailable",
        "source_http",
        "http_status",
        "dns",
        "connection_refused",
        "connection_reset",
        "unexpected_eof",
        "tls_rejected",
        "tls_handshake",
        "tls",
        "proxy",
        "transport",
        "output_too_large",
        "body_too_large",
        "unsupported_content",
        "decode_failed",
        "pdf_encrypted",
        "pdf_image_only",
        "not_found",
        "parse",
        "io",
        "storage",
        "not_running",
        "unsupported",
    ];
    let items: Vec<Value> = KINDS
        .iter()
        .map(|&kind| {
            let (exit_code, retryable, suggested_action) = base_meta_for_kind(kind);
            json!({
                "kind": kind,
                "exit_code": exit_code,
                "retryable": retryable,
                "suggested_action": suggested_action,
            })
        })
        .collect();
    Value::Array(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn enrich(err: Value, argv: &[&str]) -> (Value, ExitCode) {
        let (rendered, code) = format_cli_error(&err.to_string(), &os_args(argv));
        (serde_json::from_str(&rendered).expect("valid json"), code)
    }

    #[test]
    fn exit_code_contract_covers_all_required_kinds() {
        for (kind, expected) in [
            ("invalid_request", 2),
            ("invalid_arguments", 2),
            ("timeout", 3),
            ("stage_timeout", 3),
            ("rate_limited", 3),
            ("dns", 3),
            ("connection_reset", 3),
            ("unexpected_eof", 3),
            ("proxy", 3),
            ("auth_busy", 3),
            ("transport", 3),
            ("source_refused", 4),
            ("blocked", 4),
            ("blocked_by_policy", 4),
            ("login_required", 5),
            ("login_wall", 5),
            ("auth_required", 5),
            ("auth_consent_required", 5),
            ("auth_scope", 5),
            ("empty", 6),
            ("needs_rendering", 6),
            ("render_failed", 6),
            ("thin", 6),
            ("io", 1),
            ("parse", 1),
            ("storage", 1),
            ("not_found", 1),
            ("connection_refused", 1),
            ("tls_rejected", 1),
            ("tls_handshake", 1),
            ("source_http", 1),
            ("unavailable", 1),
            ("browser_unavailable", 1),
            ("auth_store", 1),
            ("checksum", 1),
            ("unverified", 1),
            ("unsupported", 1),
            ("shell", 1),
            ("unknown_custom_kind", 1),
        ] {
            assert_eq!(exit_code_for_kind(kind), expected, "kind={kind}");
        }
    }

    #[test]
    fn preserves_all_existing_error_fields() {
        let input = json!({
            "schema_version": 1,
            "error": {
                "kind": "source_refused",
                "message": "Blocked by Akamai",
                "hint": "Respect access restrictions",
                "status": 403,
                "final_url": "https://example.com/blocked",
                "attempts": [{"tier": "http", "ms": 42, "kind": "source_refused"}],
                "deadline": "tier_http",
                "retry_after_s": 10,
                "waf_vendor": "akamai"
            }
        });
        let (out, code) = enrich(input, &["rscr", "get", "https://example.com/blocked"]);
        assert_eq!(code, ExitCode::from(4));
        assert_eq!(out["schema_version"], 1);
        assert_eq!(out["error"]["kind"], "source_refused");
        assert_eq!(out["error"]["message"], "Blocked by Akamai");
        assert_eq!(out["error"]["hint"], "Respect access restrictions");
        assert_eq!(out["error"]["status"], 403);
        assert_eq!(out["error"]["final_url"], "https://example.com/blocked");
        assert_eq!(out["error"]["attempts"][0]["tier"], "http");
        assert_eq!(out["error"]["deadline"], "tier_http");
        assert_eq!(out["error"]["retry_after_s"], 10);
        assert_eq!(out["error"]["waf_vendor"], "akamai");
        assert_eq!(out["error"]["retryable"], false);
        assert_eq!(out["error"]["suggested_action"], "escalate_browser");
        assert_eq!(
            out["error"]["suggested_command"],
            "rustscrapling auto https://example.com/blocked"
        );
    }

    #[test]
    fn source_refused_respects_block_after_browser_or_auto() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "source_refused",
                "message": "Cloudflare challenge",
                "hint": "Respect block",
                "waf_vendor": "cloudflare"
            }
        });
        for argv in [
            &["rustscrapling", "auto", "https://example.com/"][..],
            &["rustscrapling", "fetch", "https://example.com/"][..],
            &["rustscrapling", "stealth", "https://example.com/"][..],
            &["rscr", "https://example.com/"][..],
            &[
                "rustscrapling",
                "extract",
                "fetch",
                "https://example.com/",
                "out.md",
            ][..],
        ] {
            let (out, code) = enrich(err.clone(), argv);
            assert_eq!(code, ExitCode::from(4), "{argv:?}");
            assert_eq!(out["error"]["retryable"], false, "{argv:?}");
            assert_eq!(
                out["error"]["suggested_action"], "respect_block",
                "{argv:?}"
            );
            assert!(
                out["error"].get("suggested_command").is_none(),
                "must not suggest retry after browser/auto block: {out}"
            );
        }
    }

    #[test]
    fn sanitize_url_strips_userinfo_fragments_and_secrets_while_keeping_safe_params() {
        let dirty = "https://alice:s3cr3t!@example.com/items?page=2&author=bob&lang_code=ja&access_token=tok1&api_key=k2&password=pw3&cookie=c4&session_id=s5&sig=deadbeef&code=oauth99&q=ghp_1234567890abcdef&j=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sigpart&h=Bearer%20secret#access_token=fragtok";
        let clean = sanitize_url(dirty).expect("sanitized");
        assert_eq!(
            clean,
            "https://example.com/items?page=2&author=bob&lang_code=ja"
        );
        for forbidden in [
            "alice", "s3cr3t", "tok1", "k2", "pw3", "c4", "s5", "deadbeef", "oauth99", "ghp_",
            "eyJhbGci", "Bearer", "fragtok",
        ] {
            assert!(!clean.contains(forbidden), "leaked {forbidden} in {clean}");
        }

        // Non-HTTP schemes and embedded JWT path segments are refused.
        assert_eq!(sanitize_url("ftp://user:pass@example.com/file"), None);
        assert_eq!(sanitize_url("javascript:alert(1)"), None);
        assert_eq!(
            sanitize_url(
                "https://example.com/callback/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sigpart"
            ),
            None
        );
        assert_eq!(sanitize_url("https://example.com/a\nb"), None);
    }

    #[test]
    fn skips_proxy_and_header_flags_when_extracting_target_url() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "proxy",
                "message": "Proxy connect failed",
                "hint": "Check proxy"
            }
        });
        let (out, code) = enrich(
            err,
            &[
                "rustscrapling",
                "get",
                "--proxy",
                "http://proxyuser:proxypass@proxy.internal:8080",
                "-H",
                "Authorization: Bearer topsecret",
                "--cookie",
                "session=mycookie",
                "https://u:p@example.com/report?id=7&token=leaked",
            ],
        );
        assert_eq!(code, ExitCode::from(3));
        assert_eq!(out["error"]["retryable"], true);
        assert_eq!(out["error"]["suggested_action"], "check_proxy");
        let cmd = out["error"]["suggested_command"].as_str().unwrap();
        assert_eq!(
            cmd,
            "rustscrapling get 'https://example.com/report?id=7' --direct"
        );
        for forbidden in [
            "proxyuser",
            "proxypass",
            "proxy.internal",
            "topsecret",
            "mycookie",
            "u:p@",
            "leaked",
        ] {
            assert!(!cmd.contains(forbidden), "leaked {forbidden} in {cmd}");
        }
    }

    #[test]
    fn transport_proxy_error_maps_to_transient_exit_3() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "transport",
                "message": "proxy tunnel returned 407",
                "hint": "check proxy URL and credentials"
            }
        });
        let (out, code) = enrich(err, &["rustscrapling", "get", "https://example.com/a"]);
        assert_eq!(code, ExitCode::from(3));
        assert_eq!(out["error"]["retryable"], true);
        assert_eq!(out["error"]["suggested_action"], "check_proxy");
        assert_eq!(
            out["error"]["suggested_command"],
            "rustscrapling get https://example.com/a --direct"
        );
    }

    #[test]
    fn auth_errors_suggest_target_domain_not_sso_redirect() {
        for kind in [
            "login_required",
            "auth_required",
            "auth_consent_required",
            "auth_scope",
        ] {
            let err = json!({
                "schema_version": 1,
                "error": {
                    "kind": kind,
                    "message": "Login required",
                    "hint": "Sign in",
                    "final_url": "https://accounts.google.com/v3/signin?client_id=123"
                }
            });
            let (out, code) = enrich(
                err,
                &[
                    "rscr",
                    "auto",
                    "https://user:pw@app.notion.so/private?token=xyz",
                ],
            );
            assert_eq!(code, ExitCode::from(5), "{kind}");
            assert_eq!(out["error"]["retryable"], false, "{kind}");
            assert_eq!(out["error"]["suggested_action"], "auth_add", "{kind}");
            assert_eq!(
                out["error"]["suggested_command"], "rustscrapling auth add app.notion.so",
                "{kind}"
            );
        }
    }

    #[test]
    fn mutating_methods_never_suggest_blind_retry_command() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "stage_timeout",
                "message": "Timed out",
                "hint": "Increase --timeout"
            }
        });
        let (out, code) = enrich(
            err,
            &[
                "rustscrapling",
                "post",
                "https://example.com/api/submit",
                "--data",
                "secret=123",
            ],
        );
        assert_eq!(code, ExitCode::from(3));
        assert_eq!(out["error"]["retryable"], true);
        assert_eq!(out["error"]["suggested_action"], "increase_timeout");
        assert!(out["error"].get("suggested_command").is_none());
    }

    #[test]
    fn plain_auth_errors_classify_with_matching_exit_codes() {
        let (raw, code) = format_cli_error(
            "auth_busy: auth session profile 'default' is locked",
            &os_args(&["rscr", "auth", "login", "google"]),
        );
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(code, ExitCode::from(3));
        assert_eq!(parsed["error"]["kind"], "auth_busy");
        assert_eq!(parsed["error"]["retryable"], true);
        assert_eq!(
            parsed["error"]["suggested_command"],
            "rustscrapling auth status"
        );

        let (raw, code) = format_cli_error(
            "auth_store: plain password store requires --allow-plain-store",
            &os_args(&["rscr", "auth", "login", "google"]),
        );
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(code, ExitCode::from(1));
        assert_eq!(parsed["error"]["kind"], "auth_store");
        assert_eq!(parsed["error"]["retryable"], false);
    }

    #[test]
    fn help_json_catalogs_are_consistent_with_runtime() {
        let kinds = error_kinds_catalog();
        let arr = kinds.as_array().unwrap();
        for entry in arr {
            let kind = entry["kind"].as_str().unwrap();
            assert_eq!(
                entry["exit_code"].as_u64().unwrap() as u8,
                exit_code_for_kind(kind),
                "catalog mismatch for {kind}"
            );
        }
        assert!(arr
            .iter()
            .any(|e| e["kind"] == "stage_timeout" && e["retryable"] == true));
        assert!(arr
            .iter()
            .any(|e| e["kind"] == "timeout" && e["retryable"] == true));
        assert_eq!(exit_codes_catalog().as_array().unwrap().len(), 7);
    }

    #[test]
    fn extract_invalid_arguments_suggests_runnable_extract_usage() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "invalid_arguments",
                "message": "unrecognized subcommand 'https://example.com'",
                "hint": "Specify a subcommand"
            }
        });

        let (out, code) = enrich(
            err.clone(),
            &[
                "rscr",
                "extract",
                "https://example.com/page",
                "-o",
                "out.html",
            ],
        );
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(out["error"]["suggested_action"], "fix_arguments");
        assert_eq!(
            out["error"]["suggested_command"],
            "rustscrapling extract get https://example.com/page <OUTPUT_FILE>"
        );

        let (out_secret, code) = enrich(
            err.clone(),
            &[
                "rscr",
                "extract",
                "https://alice:secret@example.com/page?token=tok123&p=1",
                "-o",
                "out.html",
            ],
        );
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(
            out_secret["error"]["suggested_command"],
            "rustscrapling extract get 'https://example.com/page?p=1' <OUTPUT_FILE>"
        );

        let (out_fetch, code) = enrich(
            err.clone(),
            &[
                "rscr",
                "extract",
                "fetch",
                "--output",
                "out.md",
                "https://example.com/app",
            ],
        );
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(
            out_fetch["error"]["suggested_command"],
            "rustscrapling extract fetch https://example.com/app <OUTPUT_FILE>"
        );

        let (out_unknown, code) = enrich(err, &["rscr", "extract", "no-such-command"]);
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(
            out_unknown["error"]["suggested_command"],
            "rustscrapling extract get <URL> <OUTPUT_FILE>"
        );
    }

    #[test]
    fn redirect_loop_error_suggests_canonical_root_and_check_redirects() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "transport",
                "message": "Browser navigation hit a redirect loop (too many redirects) at https://gigazine.net/news/",
                "hint": "Target URL triggered a browser redirect loop; try the canonical URL (https://gigazine.net/) or inspect redirects with `rscr get --no-redirects`"
            }
        });
        let (out, code) = enrich(err, &["rscr", "auto", "https://gigazine.net/news/"]);
        assert_eq!(code, ExitCode::from(3));
        assert_eq!(out["error"]["retryable"], false);
        assert_eq!(out["error"]["suggested_action"], "check_redirects");
        assert_eq!(
            out["error"]["suggested_command"],
            "rustscrapling auto https://gigazine.net/"
        );

        let root_err = json!({
            "schema_version": 1,
            "error": {
                "kind": "transport",
                "message": "Browser navigation hit a redirect loop (too many redirects) at https://gigazine.net/",
                "hint": "Target URL triggered a browser redirect loop"
            }
        });
        let (root_out, _) = enrich(root_err, &["rscr", "auto", "https://gigazine.net/"]);
        assert_eq!(root_out["error"]["suggested_action"], "check_redirects");
        assert_eq!(
            root_out["error"]["suggested_command"],
            "rustscrapling get https://gigazine.net/ --no-redirects"
        );
    }

    #[test]
    fn default_auto_timeout_suggests_60s_while_research_suggests_30s() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "stage_timeout",
                "message": "HTTP tier timed out after 15000ms",
                "hint": "Increase --timeout or retry later"
            }
        });
        let (auto_out, _) = enrich(err.clone(), &["rscr", "auto", "https://gigazine.net/news/"]);
        assert_eq!(
            auto_out["error"]["suggested_command"],
            "rustscrapling auto https://gigazine.net/news/ --timeout 60"
        );

        let (explicit_out, _) = enrich(
            err,
            &[
                "rscr",
                "auto",
                "https://gigazine.net/news/",
                "--timeout",
                "10",
            ],
        );
        assert_eq!(
            explicit_out["error"]["suggested_command"],
            "rustscrapling auto https://gigazine.net/news/ --timeout 30"
        );
    }

    #[test]
    fn recovery_commands_cover_all_common_failure_kinds() {
        let cases: &[(&str, &[&str], &str, &str, u8)] = &[
            (
                "bot_wall",
                &["rscr", "get", "https://example.com/protected"],
                "rscr fetch https://example.com/protected",
                "escalate_browser",
                4,
            ),
            (
                "soft_404",
                &["rscr", "get", "https://example.com/app"],
                "rscr fetch https://example.com/app",
                "escalate_browser",
                6,
            ),
            (
                "timeout",
                &["rscr", "auto", "https://example.com/slow"],
                "rscr auto https://example.com/slow --timeout 30",
                "increase_timeout",
                3,
            ),
            (
                "browser_missing",
                &["rscr", "fetch", "https://example.com/spa"],
                "rscr install obscura",
                "install_browser",
                1,
            ),
            (
                "x_backend_unavailable",
                &["rscr", "x", "search", "rust"],
                "rscr x doctor --probe",
                "check_x_backends",
                3,
            ),
            (
                "rate_limited",
                &["rscr", "auto", "https://example.com/api"],
                "rscr auto https://example.com/api --profile low-load",
                "wait_retry_after",
                3,
            ),
            (
                "auth_required",
                &["rscr", "auto", "https://app.example.com/private"],
                "rscr auth add app.example.com",
                "auth_add",
                5,
            ),
            (
                "invalid_url",
                &["rscr", "auto", "not-a-url"],
                "rscr auto --help",
                "fix_arguments",
                2,
            ),
        ];

        for &(kind, argv, expected_cmd, expected_action, expected_code) in cases {
            let err = json!({
                "schema_version": 1,
                "error": {
                    "kind": kind,
                    "message": format!("synthetic {kind}"),
                    "hint": "default hint"
                }
            });
            let (out, code) = enrich(err, argv);
            assert_eq!(code, ExitCode::from(expected_code), "kind={kind}");
            assert_eq!(
                out["error"]["suggested_action"], expected_action,
                "kind={kind}"
            );
            assert_eq!(
                out["error"]["recovery_command"], expected_cmd,
                "kind={kind} out={out}"
            );
            assert!(
                out["error"]["human_hint"]
                    .as_str()
                    .is_some_and(|h| h.contains(expected_cmd)),
                "human_hint should include recovery_command for {kind}: {out}"
            );
        }
    }

    #[test]
    fn bot_wall_escalates_to_stealth_when_browser_already_tried() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "bot_wall",
                "message": "Bot challenge encountered in browser",
                "hint": "Try stealth"
            }
        });
        let (out, code) = enrich(err, &["rscr", "fetch", "https://example.com/wall"]);
        assert_eq!(code, ExitCode::from(4));
        assert_eq!(out["error"]["suggested_action"], "use_stealth");
        assert_eq!(
            out["error"]["recovery_command"],
            "rscr stealth https://example.com/wall"
        );
    }

    #[test]
    fn invalid_arguments_with_subcommand_typo_emits_did_you_mean_recovery() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "invalid_arguments",
                "message": "unrecognized subcommand 'fethc'",
                "hint": "See --help"
            }
        });
        let (out, code) = enrich(err, &["rscr", "fethc", "https://example.com/page"]);
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(
            out["error"]["recovery_command"],
            "rscr fetch https://example.com/page"
        );
        let hint = out["error"]["human_hint"].as_str().unwrap();
        assert!(hint.contains("did you mean `fetch`"), "hint={hint}");
    }

    #[test]
    fn format_human_stderr_hint_respects_color_toggle() {
        let err = json!({
            "schema_version": 1,
            "error": {
                "kind": "x_backend_unavailable",
                "message": "No X backend responded",
                "hint": "Run doctor"
            }
        });
        let (out, _) = enrich(err, &["rscr", "x", "search", "rust"]);
        let plain = format_human_stderr_hint(&out, false).expect("plain hint");
        assert!(!plain.contains('\x1b'));
        assert!(plain.contains("error[x_backend_unavailable]"));
        assert!(plain.contains("rscr x doctor --probe"));

        let colored = format_human_stderr_hint(&out, true).expect("colored hint");
        assert!(colored.contains("\x1b[31m"));
        assert!(colored.contains("rscr x doctor --probe"));
    }
}
