//! CLI lifecycle for the authenticated, loopback-only shared fetch service.
//! No token is ever placed in command-line arguments or stdout.

use crate::browser_adapter::BrowserLane;
use clap::{Args, Subcommand};
use rustscrapling_daemon::{DaemonClient, DaemonConfig, DaemonError, DaemonServer};
use rustscrapling_fetch::{FetchOptions, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions};
use serde_json::json;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

pub(crate) const STATE_FILE_ENV: &str = "RUSTSCRAPLING_DAEMON_STATE_FILE";

#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// State file path; defaults to the private rustscrapling directory.
    #[arg(long, global = true)]
    state_file: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Start in the background; print a non-secret status receipt.
    Start {
        /// Ignore proxy environment variables in the daemon fetcher.
        #[arg(long)]
        direct: bool,
        #[command(flatten)]
        limitbreak: crate::limitbreak::LimitBreakArgs,
    },
    /// Stop a running daemon using its authenticated local IPC.
    Stop,
    /// Show daemon health and shared-fetch counters (never the auth token).
    Status,
    /// Internal worker process; not intended for direct invocation.
    #[command(hide = true)]
    Serve {
        #[arg(long)]
        direct: bool,
        #[command(flatten)]
        limitbreak: crate::limitbreak::LimitBreakArgs,
    },
    /// Open, reuse, or persist named browser/HTTP sessions hosted by the daemon.
    Session(crate::sessions::SessionArgs),
    /// Search recent upstream requests recorded by the daemon.
    Network(crate::sessions::NetworkArgs),
    /// Inspect, export, or import per-domain tier learning statistics (no URLs or bodies).
    Learning {
        #[command(subcommand)]
        action: crate::cli_args::LearningAction,
    },
}

fn config(path: Option<PathBuf>) -> DaemonConfig {
    DaemonConfig {
        state_file: path.unwrap_or_else(state_file),
        public_only: crate::policy::public_only(),
        ..DaemonConfig::default()
    }
}

pub(crate) fn state_file() -> PathBuf {
    std::env::var_os(STATE_FILE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| DaemonConfig::default().state_file)
}

/// Discover a running local daemon that matches this process's network policy
/// and LimitBreak configuration. Returns `Ok(None)` when no daemon is running
/// or when policy/LimitBreak settings differ; authentication and state-file
/// errors propagate so tampered credentials never silently fall back.
pub(crate) async fn discover_compatible_client(
    limitbreak: Option<&rustscrapling_fetch::LimitBreakRuntime>,
) -> Result<Option<DaemonClient>, String> {
    let state = state_file();
    let Some((client, status)) = DaemonClient::discover_with_status(&state)
        .await
        .map_err(|e| typed_error(&e))?
    else {
        return Ok(None);
    };
    // A daemon started without RUSTSCRAPLING_PUBLIC_ONLY would fetch what
    // this process must refuse; the request is fetched directly instead (D-042).
    if crate::policy::public_only() && !status.public_only {
        return Ok(None);
    }
    // Never silently mix a LimitBreak-enabled daemon with a disabled CLI call,
    // or serve a different LimitBreak profile than the caller requested (D-060).
    let expected_lb = crate::limitbreak::daemon_info(limitbreak);
    if status.limitbreak != expected_lb {
        return Ok(None);
    }
    Ok(Some(client))
}

pub(crate) fn typed_error(err: &DaemonError) -> String {
    // Backend error descriptions can contain URLs/credentials. Preserve the
    // typed kind and fixed hint, but never echo untrusted upstream text.
    let hint = match err.kind.as_str() {
        "unauthorized" => "Check the daemon state file and its access permissions",
        "timeout" | "stage_timeout" | "io" => "Check whether the local daemon is still running",
        "invalid_request" => "Check the requested URL and HTTP method",
        "blocked" | "source_refused" => "Respect the source access restrictions",
        "unavailable" | "browser_unavailable" => {
            "Run `rustscrapling install obscura` (or configure a browser), then restart the daemon"
        }
        "browser" => "Check the Obscura or Chrome browser the daemon uses",
        "empty" | "needs_rendering" => "Use a browser tier or inspect the source content",
        "decode_failed" => "Inspect the declared charset",
        "source_http" | "http_status" => "Inspect the HTTP status and response body",
        "plugin" => "Check the configured LimitBreak plugin or hook",
        "state" | "permission" => "Check the private state file and directory",
        _ => "Check daemon configuration or use daemon status",
    };
    let mut document = json!({"schema_version":1,"error":{"kind":err.kind,"message":format!("daemon {}",err.kind),"hint":hint}});
    if let Some(status) = err.status {
        document["error"]["status"] = json!(status);
    }
    document.to_string()
}

pub fn run(args: DaemonArgs) -> Result<(), String> {
    match args.action {
        Action::Session(session_args) => {
            return crate::sessions::run_session(session_args, args.state_file);
        }
        Action::Network(network_args) => {
            return crate::sessions::run_network(network_args, args.state_file);
        }
        Action::Learning { action } => {
            return crate::admin_cmds::run_learning(action);
        }
        _ => {}
    }
    let cfg = config(args.state_file);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all().build()
        .map_err(|_| json!({"schema_version":1,"error":{"kind":"runtime","message":"Tokio runtime initialization failed"}}).to_string())?;
    match args.action {
        Action::Start { direct, limitbreak } => runtime.block_on(start(cfg, direct, limitbreak)),
        Action::Status => runtime.block_on(async {
            let (_client, status) = DaemonClient::discover_with_status(&cfg.state_file)
                .await
                .map_err(|e| typed_error(&e))?
                .ok_or_else(not_running)?;
            println!(
                "{}",
                json!({"schema_version":1,"daemon":{"running":true,"status":status}})
            );
            Ok(())
        }),
        Action::Stop => runtime.block_on(async {
            let client = DaemonClient::discover(&cfg.state_file)
                .await
                .map_err(|e| typed_error(&e))?
                .ok_or_else(not_running)?;
            client.stop().await.map_err(|e| typed_error(&e))?;
            println!("{}", json!({"schema_version":1,"daemon":{"stopping":true}}));
            Ok(())
        }),
        Action::Serve { direct, limitbreak } => runtime.block_on(serve(cfg, direct, limitbreak)),
        Action::Session(_) | Action::Network(_) | Action::Learning { .. } => unreachable!(),
    }
}

fn start_refusal(err: &DaemonError) -> String {
    match err.kind.as_str() {
        "already_running" => json!({"schema_version":1,"error":{"kind":"already_running","message":"Daemon is already running","hint":"Use daemon status"}}).to_string(),
        "stale_state" => json!({"schema_version":1,"error":{"kind":"stale_state","message":"An inactive daemon state file exists","hint":"Inspect it before moving or deleting it"}}).to_string(),
        _ => typed_error(err),
    }
}

fn not_running() -> String {
    json!({"schema_version":1,"error":{"kind":"not_running","message":"No active local daemon","hint":"Run rustscrapling daemon start"}}).to_string()
}

async fn start(
    cfg: DaemonConfig,
    direct: bool,
    limitbreak: crate::limitbreak::LimitBreakArgs,
) -> Result<(), String> {
    // Validate LimitBreak flags/env before spawning the background daemon so a
    // bad --profile fails immediately with a typed error.
    let resolved_lb = limitbreak.resolve()?;
    // A live daemon is `already_running`; a state file left by a daemon that
    // provably died (crash, OOM kill, reboot) is removed; anything uncertain
    // stays `stale_state` and is never replaced.
    rustscrapling_daemon::reclaim_stale_state(&cfg.state_file)
        .await
        .map_err(|e| start_refusal(&e))?;
    let executable = std::env::current_exe().map_err(|_| {
        json!({
            "schema_version":1,
            "error":{"kind":"spawn","message":"Cannot locate daemon executable"}
        })
        .to_string()
    })?;
    let mut command = Command::new(executable);
    command
        .arg("daemon")
        .arg("--state-file")
        .arg(&cfg.state_file)
        .arg("serve");
    if direct {
        command.arg("--direct");
    }
    if let Some(lb) = &resolved_lb {
        if lb.limitbreak_enabled() {
            command.arg("--limitbreak");
        }
        if let Some(explicit) = lb.explicit_profile() {
            command.arg("--profile").arg(explicit.as_str());
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|_| json!({"schema_version":1,"error":{"kind":"spawn","message":"Could not launch daemon process"}}).to_string())?;
    for attempt in 0..80 {
        // Child creates the state file before it begins accepting. A read of
        // the partially written state file is a transient startup condition.
        let discovered = match DaemonClient::discover_with_status(&cfg.state_file).await {
            Ok(discovered) => discovered,
            Err(err) if matches!(err.kind.as_str(), "io" | "state") => None,
            Err(err) => return Err(typed_error(&err)),
        };
        if let Some((_client, status)) = discovered {
            // Do not print the state file contents or token.
            println!(
                "{}",
                json!({"schema_version":1,"daemon":{"started":true,"status":status}})
            );
            return Ok(());
        }
        if child
            .try_wait()
            .map_err(|_| {
                json!({
                    "schema_version":1,
                    "error":{"kind":"startup","message":"Could not query daemon process"}
                })
                .to_string()
            })?
            .is_some()
        {
            return Err(json!({"schema_version":1,"error":{"kind":"startup","message":"Daemon exited before startup","hint":"Check the state directory permissions and configuration"}}).to_string());
        }
        let backoff_ms = if attempt < 10 {
            15
        } else if attempt < 30 {
            50
        } else {
            100
        };
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
    }
    Err(json!({"schema_version":1,"error":{"kind":"timeout","message":"Daemon did not become ready","hint":"Check daemon status and state directory permissions"}}).to_string())
}

/// Best-effort IPC call asking a running daemon to release any auth browser
/// profile handles before `auth login` / `auth add` (#122 M2).
pub fn try_release_auth_profile(session: &str) -> bool {
    let state_file = DaemonConfig::default().state_file;
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    let session_owned = session.to_owned();
    rt.block_on(async move {
        let Ok(Some(client)) = DaemonClient::discover(&state_file).await else {
            return false;
        };
        client
            .release_auth_profile(session_owned)
            .await
            .unwrap_or(false)
    })
}

const DAEMON_BROWSER_POOL: usize = 3;
const BROWSER_PREWARM_ENV: &str = "RUSTSCRAPLING_BROWSER_PREWARM";

/// Decide whether the daemon should pre-warm Chrome at startup (D-041, D-059).
/// By default, Chrome is only pre-warmed when the persisted host learning
/// state already contains at least one host that used Chrome for Cloudflare,
/// so deployments that never hit Cloudflare keep zero idle Chrome processes.
/// `RUSTSCRAPLING_BROWSER_PREWARM` overrides this (`1`/`true`/`yes`/`on` forces
/// pre-warm, `0`/`false`/`no`/`off` disables it).
fn should_prewarm_cloudflare(has_learned_cloudflare_host: bool) -> bool {
    let raw = std::env::var(BROWSER_PREWARM_ENV).ok();
    should_prewarm_with_env(raw.as_deref(), has_learned_cloudflare_host)
}

fn should_prewarm_with_env(env_value: Option<&str>, has_learned_cloudflare_host: bool) -> bool {
    match env_value.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value)
            if matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            ) =>
        {
            false
        }
        Some(value)
            if matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ) =>
        {
            true
        }
        _ => has_learned_cloudflare_host,
    }
}

fn resolve_distill_store_if_present(
    store: rustscrapling_fetch::DistillStore,
) -> Option<std::sync::Arc<rustscrapling_fetch::DistillStore>> {
    store.dir().exists().then(|| std::sync::Arc::new(store))
}

fn resolve_adapter_store_if_present(
    store: rustscrapling_fetch::AdapterStore,
) -> Option<std::sync::Arc<rustscrapling_fetch::AdapterStore>> {
    store.dir().exists().then(|| std::sync::Arc::new(store))
}

async fn serve(
    mut cfg: DaemonConfig,
    direct: bool,
    limitbreak: crate::limitbreak::LimitBreakArgs,
) -> Result<(), String> {
    let lb = limitbreak.resolve()?;
    if let Some(runtime) = &lb {
        cfg.limitbreak = crate::limitbreak::daemon_info(Some(runtime));
        if let Some(delay_ms) = runtime.profile_spec().delay_ms {
            cfg.site_interval = Duration::from_millis(delay_ms);
        }
    }
    let mut options = HttpOptions {
        direct,
        ..HttpOptions::default()
    };
    crate::policy::guard_http(&mut options);
    let http = HttpClient::new(options).map_err(|e| json!({"schema_version":1,"error":{"kind":e.kind.as_str(),"message":"Could not initialize daemon HTTP client","hint":"Check proxy and TLS configuration"}}).to_string())?;
    let mut fetcher = Fetcher::new(http, FetchOptions::default());
    if let Some(store) =
        resolve_distill_store_if_present(rustscrapling_fetch::DistillStore::open_default())
    {
        fetcher = fetcher.with_distill_store(store);
    }
    if let Some(store) =
        resolve_adapter_store_if_present(rustscrapling_fetch::AdapterStore::open_default())
    {
        fetcher = fetcher.with_adapter_store(store);
    }
    if let Some(runtime) = &lb {
        fetcher = fetcher.with_limitbreak(std::sync::Arc::clone(runtime));
    }
    // The daemon serves overlapping requests: three browsers per engine run
    // them in parallel instead of in a queue (#41).
    crate::browser_adapter::set_default_pool_size(DAEMON_BROWSER_POOL);
    let browser_lane = BrowserLane::open_configured(crate::browser_adapter::BrowserLaneOptions {
        chrome_no_sandbox: rustscrapling_browser::chrome_no_sandbox_from_env(),
        limitbreak: lb.clone(),
        ..Default::default()
    });
    if let Some(browser) = &browser_lane {
        fetcher = fetcher.with_browser(browser.backend());
    }
    if rustscrapling_fetch::auth::daemon_auth_enabled() {
        if let Some(auth_runtime) =
            crate::auth_cdp::runtime_for_daemon(rustscrapling_browser::chrome_no_sandbox_from_env())
        {
            fetcher = fetcher.with_auth(auth_runtime);
        }
    }
    // Host the MCP executor so browser/HTTP sessions opened by one CLI call
    // stay alive for the next (the same core the MCP server runs).
    let tools: std::sync::Arc<dyn rustscrapling_daemon::ToolHost> =
        std::sync::Arc::new(McpToolHost(crate::policy::mcp_server_with_limitbreak(lb)));
    let daemon = DaemonServer::start_with_fetcher_and_tools(cfg, fetcher, tools)
        .await
        .map_err(|e| typed_error(&e))?;
    // Pre-warm Chrome and its default tab in the background once the IPC
    // listener is live, only when the persisted learning state records at
    // least one host that used Chrome for Cloudflare (D-041, D-059) or when
    // explicitly enabled via `RUSTSCRAPLING_BROWSER_PREWARM`.
    if let Some(browser) = &browser_lane {
        let stats_lane = std::sync::Arc::clone(browser);
        daemon.set_browser_idle_stats(std::sync::Arc::new(move || stats_lane.idle_stats()));
        browser.start_idle_reaper();
        if should_prewarm_cloudflare(daemon.has_cloudflare_chrome_hosts()) {
            browser.warm_up_cloudflare();
        }
    }
    let outcome = daemon
        .wait_or_terminate()
        .await
        .map_err(|e| typed_error(&e));
    if let Some(browser) = &browser_lane {
        browser.shutdown().await;
    }
    outcome
}

/// Daemon-side adapter from IPC tool calls to the MCP executor.
struct McpToolHost(rustscrapling_mcp::RustScraplingMcp);

impl rustscrapling_daemon::ToolHost for McpToolHost {
    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> rustscrapling_daemon::ToolFuture<'a> {
        Box::pin(async move {
            let result = self
                .0
                .execute_tool(name, arguments)
                .await
                .map_err(|error| DaemonError::new("invalid_request", error.message.to_string()))?;
            serde_json::to_value(result)
                .map_err(|error| DaemonError::new("internal", error.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::should_prewarm_with_env;

    #[test]
    fn prewarm_follows_learned_cloudflare_hosts_unless_overridden() {
        assert!(!should_prewarm_with_env(None, false));
        assert!(should_prewarm_with_env(None, true));
        assert!(!should_prewarm_with_env(Some(""), false));
        assert!(should_prewarm_with_env(Some(""), true));
        assert!(!should_prewarm_with_env(Some("0"), true));
        assert!(!should_prewarm_with_env(Some("false"), true));
        assert!(!should_prewarm_with_env(Some("off"), true));
        assert!(should_prewarm_with_env(Some("1"), false));
        assert!(should_prewarm_with_env(Some("true"), false));
        assert!(should_prewarm_with_env(Some("on"), false));
    }

    #[test]
    fn default_stores_attach_only_when_directory_exists() {
        let missing = std::env::temp_dir().join(format!(
            "rustscrapling-daemon-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&missing);
        assert!(
            super::resolve_distill_store_if_present(rustscrapling_fetch::DistillStore::new(
                missing.clone()
            ))
            .is_none()
        );
        assert!(
            super::resolve_adapter_store_if_present(rustscrapling_fetch::AdapterStore::new(
                missing.clone()
            ))
            .is_none()
        );

        let existing = std::env::temp_dir().join(format!(
            "rustscrapling-daemon-existing-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&existing).expect("create temp store dir");
        assert!(
            super::resolve_distill_store_if_present(rustscrapling_fetch::DistillStore::new(
                existing.clone()
            ))
            .is_some()
        );
        assert!(
            super::resolve_adapter_store_if_present(rustscrapling_fetch::AdapterStore::new(
                existing.clone()
            ))
            .is_some()
        );
        let _ = std::fs::remove_dir_all(&existing);
    }
}
