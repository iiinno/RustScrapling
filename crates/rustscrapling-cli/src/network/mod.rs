//! CLI HTTP acquisition and structured content output (Plan 6.1, 7.1).
//! Browser/auto commands use the separate fetch policy when it is connected;
//! this module never reports an unattempted browser or HTTP/3 connection.

mod daemon_bridge;
mod execute;
mod format;
mod media_fastpath;
mod options;

use std::path::PathBuf;

use clap::{Args, ValueEnum};

pub(crate) use daemon_bridge::daemon_compatible;
pub(crate) use execute::{
    fetch_request_document_with_rate_limiter, fetch_tier_document_with_rate_limiter,
};
pub use execute::{run_markdown, run_request, run_tier};
pub(crate) use format::{emit_output, validate_and_extract, validate_extracted_content};
pub(crate) use options::{archive_header_line, refuse_browser_only_options};

#[cfg(test)]
use execute::{
    auto_http_fast_path_eligible, available_backends_for_options, classify_auto_http_response,
    plan_backend_selection_with_ledger, AutoHttpEscalation,
};
#[cfg(test)]
use format::*;
#[cfg(test)]
use options::*;
#[cfg(test)]
use rustscrapling_browser::InitScript;
#[cfg(test)]
use rustscrapling_extract::PdfError;
#[cfg(test)]
use rustscrapling_fetch::{FetchError, FetchErrorKind, FetchTier, Persona};
#[cfg(test)]
use serde_json::{json, Value};
#[cfg(test)]
use std::time::Duration;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum OutputFormat {
    Json,
    #[value(alias = "jsonl")]
    Ndjson,
    Md,
    Text,
    Html,
    Csv,
}

#[derive(Clone, Debug, Args)]
pub struct RequestOptions {
    /// Response format (JSON by default).
    #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
    pub format: OutputFormat,
    /// Save the entire response to a file, leaving only a JSON receipt on stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Maximum number of Unicode characters printed to stdout.
    #[arg(long)]
    pub max_chars: Option<usize>,
    /// Filter extracted content to matching passages (with heading context) and rank JSON paragraphs.
    #[arg(long)]
    pub query: Option<String>,
    /// Browser emulation profile, e.g. chrome_147.
    #[arg(long)]
    pub impersonate: Option<String>,
    /// Explicit HTTP(S)/SOCKS proxy URL.
    #[arg(long)]
    pub proxy: Option<String>,
    /// Requests beyond the first try, when safe to retry.
    #[arg(long, default_value_t = 2)]
    pub retries: u32,
    /// Total timeout in seconds.
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,
    /// Try HTTP/3 first, falling back when it fails.
    #[arg(long)]
    pub http3: bool,
    /// Do not follow HTTP redirect responses.
    #[arg(long)]
    pub no_redirects: bool,
    /// Disable environment proxy lookup and all explicit proxies.
    #[arg(long, conflicts_with = "proxy")]
    pub direct: bool,
    /// Custom PEM certificate authority bundle; TLS verification stays on.
    #[arg(long)]
    pub ca_bundle: Option<PathBuf>,
    /// Request body for POST, PUT and other HTTP methods.
    #[arg(long)]
    pub data: Option<String>,
    /// Chrome/Chromium executable. A private temporary profile is created.
    #[arg(long, conflicts_with = "obscura_path")]
    pub chrome_path: Option<PathBuf>,
    /// Obscura executable. `obscura serve --stealth` is started on a private
    /// loopback port for this run and stopped afterwards.
    #[arg(long)]
    pub obscura_path: Option<PathBuf>,
    /// Attach to an existing browser-level CDP websocket (ws://.../devtools/browser/...).
    #[arg(long)]
    pub cdp_url: Option<String>,
    /// JavaScript file run in every page this run creates, before the page's
    /// own scripts (upstream `init_script`). An absolute path; read once, so a
    /// file that changes later does not change this run.
    #[arg(long, value_name = "PATH")]
    pub init_script: Option<PathBuf>,
    /// Wait for network idle after page load in browser tiers (auto/fetch/stealth).
    #[arg(long)]
    pub network_idle: bool,
    /// Additional wait in milliseconds after page load in browser tiers.
    #[arg(long, value_name = "MS")]
    pub wait: Option<u64>,
    /// Wait for a CSS selector to become visible in browser tiers.
    #[arg(long, value_name = "CSS")]
    pub wait_selector: Option<String>,
    /// Non-destructively unfold closed <details>, aria-expanded accordions, [role="tab"] panels, and safe "Show more" controls in browser tiers.
    #[arg(long)]
    pub unfold: bool,
    /// Launch Chrome with `--no-sandbox` (unsafe; only for root or containers without a usable sandbox).
    #[arg(long)]
    pub chrome_no_sandbox: bool,
    /// Override IANA timezone ID (e.g. Asia/Tokyo, America/New_York) across HTTP and browser tiers.
    #[arg(long, value_name = "IANA_TZ")]
    pub timezone: Option<String>,
    /// Override BCP 47 locale (e.g. ja-JP, en-US) across HTTP and browser tiers.
    #[arg(long, value_name = "BCP47")]
    pub locale: Option<String>,
    /// Override HTTP Accept-Language header (and browser navigator.languages).
    #[arg(long, value_name = "VALUE")]
    pub accept_language: Option<String>,
    /// Local offline GeoIP CSV database path (overrides RUSTSCRAPLING_GEOIP_DB).
    #[arg(long, value_name = "PATH")]
    pub geoip_db: Option<PathBuf>,
    /// Probe `<origin>/llms.txt` and `<origin>/llms-full.txt` first (Rung -1), falling back to the target URL.
    #[arg(long)]
    pub llms_txt: bool,
    /// Consistent cross-layer persona preset name (e.g. chrome_mac_ja, firefox_linux_en) or JSON file path.
    #[arg(long, value_name = "NAME")]
    pub persona: Option<String>,
    /// Fall back to the latest Wayback Machine 200 snapshot on 404, 410, DNS failure, or connection refused.
    #[arg(long)]
    pub archive_fallback: bool,
    /// Proactively warm up the session with bounded same-origin read-only hops (max 3) before fetching the target.
    #[arg(long)]
    pub warmup: bool,
    /// Route supported platform URLs (X, Reddit, HN, arXiv, GitHub) through login-free public mirrors and native APIs.
    #[arg(long, conflicts_with = "no_mirror")]
    pub mirror: bool,
    /// Disable public mirror and native endpoint routing even when RUSTSCRAPLING_MIRROR_CONFIG is set.
    #[arg(long, conflicts_with = "mirror")]
    pub no_mirror: bool,
    /// Custom TOML mirror router configuration file (overrides built-in mirror URLs, priorities, and rules).
    #[arg(long, value_name = "PATH", conflicts_with = "no_mirror")]
    pub mirror_config: Option<PathBuf>,
    /// Authenticate with a Read-Only Auth Vault profile (GET/HEAD only, domain-scoped, zero secret exposure).
    #[arg(long, value_name = "PROFILE")]
    pub vault_profile: Option<String>,
    /// Path to the encrypted Auth Vault file (overrides RUSTSCRAPLING_VAULT_PATH).
    #[arg(long = "vault", value_name = "PATH")]
    pub vault_path: Option<PathBuf>,
    /// Disable automatic Ladder Rung 0 Distilled API replay even when a stored playbook matches.
    #[arg(long)]
    pub no_distill: bool,
    /// Override the Auto-API Distiller playbook store directory (default: RUSTSCRAPLING_DISTILL_DIR).
    #[arg(long, value_name = "DIR")]
    pub distill_dir: Option<PathBuf>,
    /// Disable automatic HAR-to-API site adapter execution even when a stored adapter matches.
    #[arg(long)]
    pub no_adapter: bool,
    /// Override the HAR-to-API site adapter store directory (default: RUSTSCRAPLING_ADAPTER_DIR).
    #[arg(long, value_name = "DIR")]
    pub adapter_dir: Option<PathBuf>,
    /// Opt-in Local Research Brain: auto-index the fetched document into the local BM25 store (default: off).
    #[arg(long)]
    pub use_brain: bool,
    /// Local Research Brain storage directory (overrides RUSTSCRAPLING_BRAIN_DIR).
    #[arg(long, value_name = "DIR")]
    pub brain_dir: Option<PathBuf>,
    /// Freshness TTL in seconds for entries indexed into the Local Research Brain.
    #[arg(long, value_name = "SECS")]
    pub brain_ttl: Option<u64>,
    #[command(flatten)]
    pub limitbreak: crate::limitbreak::LimitBreakArgs,
    #[command(flatten)]
    pub output_controls: crate::output_controls::OutputControlArgs,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wiring_tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        opts: RequestOptions,
    }

    #[test]
    fn compose_browser_init_script_prepends_persona_before_user_script() {
        let persona = Persona::load("chrome_mac_ja").expect("builtin persona");
        let user = InitScript::from_source("window.__userMarker = 42;");

        let only_persona = compose_browser_init_script(Some(&persona), None)
            .expect("persona init script should be produced");
        assert!(only_persona.source().contains("navigator"));
        assert!(only_persona.source().contains("ja-JP"));

        let combined = compose_browser_init_script(Some(&persona), Some(user.clone()))
            .expect("combined init script");
        let persona_pos = combined
            .source()
            .find("Object.defineProperty(navigator, 'language'")
            .expect("persona override present");
        let user_pos = combined
            .source()
            .find("window.__userMarker = 42;")
            .expect("user script present");
        assert!(
            persona_pos < user_pos,
            "persona init script must run before user --init-script"
        );

        let only_user = compose_browser_init_script(None, Some(user))
            .expect("user script preserved without persona");
        assert_eq!(only_user.source(), "window.__userMarker = 42;");
        assert!(compose_browser_init_script(None, None).is_none());
    }

    #[test]
    fn browser_lane_fingerprint_activates_for_vault_resolved_persona() {
        let plain = Wrapper::parse_from(["test"]);
        let persona = Persona::load("chrome_mac_ja").expect("builtin persona");
        let fp = resolve_fingerprint_with_persona(&plain.opts, Some(&persona));

        // Without persona_active (and no CLI flags), no override is emitted.
        assert!(browser_lane_fingerprint_with_persona(&plain.opts, false, &fp).is_none());
        // With persona resolved via --vault-profile, CDP fingerprint override is populated.
        let resolved = browser_lane_fingerprint_with_persona(&plain.opts, true, &fp)
            .expect("vault-resolved persona must populate BrowserLaneOptions::fingerprint");
        assert_eq!(resolved.timezone, fp.timezone);
        assert_eq!(resolved.locale, fp.locale);
    }

    #[test]
    fn daemon_compatible_rejects_custom_distill_dir_flag_and_env() {
        let plain = Wrapper::parse_from(["test"]);
        let prev = std::env::var_os(rustscrapling_fetch::DISTILL_DIR_ENV);
        // SAFETY: serialized within this test; restored immediately after check.
        std::env::set_var(rustscrapling_fetch::DISTILL_DIR_ENV, "/tmp/custom-distill");
        let compat_with_env = daemon_compatible(&plain.opts);
        match prev {
            Some(v) => std::env::set_var(rustscrapling_fetch::DISTILL_DIR_ENV, v),
            None => std::env::remove_var(rustscrapling_fetch::DISTILL_DIR_ENV),
        }
        assert!(
            !compat_with_env,
            "RUSTSCRAPLING_DISTILL_DIR must bypass daemon routing"
        );

        let flagged = Wrapper::parse_from(["test", "--distill-dir", "/tmp/custom-distill"]);
        assert!(!daemon_compatible(&flagged.opts));
    }
}
