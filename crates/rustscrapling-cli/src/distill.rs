//! `rscr distill` CLI commands for Auto-API Distiller (#287).
//!
//! Captures XHR / Fetch / GraphQL JSON exchanges from a browser render (or
//! from a saved capture fixture via `--from-capture`), distills the primary
//! backing JSON API into a secret-free [`DistilledPlaybook`], persists it for
//! Ladder Rung 0 promotion, and supports listing, inspecting, replaying, and
//! removing stored playbooks.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use rustscrapling_browser::installed::{installed_chrome, obscura_executable};
use rustscrapling_browser::{BrowserClient, BrowserGetOptions, LaunchOptions, NetworkRecord};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_fetch::{
    distill_from_exchanges, execute_distilled_playbook, AimdConfig, CapturedExchange,
    DistillOptions, DistillStore, DistilledPlaybook, HostRateController,
};
use rustscrapling_http::{HttpClient, HttpOptions};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum DistillOutputFormat {
    Json,
    Toml,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct DistillArgs {
    #[command(subcommand)]
    pub action: Option<DistillAction>,

    /// Target SPA page URL to distill (when invoked as `rscr distill <URL>`).
    pub url: Option<String>,

    /// Optional focus query string to prioritize matching JSON API responses.
    #[arg(long, value_name = "TEXT")]
    pub query: Option<String>,

    /// Optional CSS selector whose rendered text is matched against JSON responses.
    #[arg(long, value_name = "CSS")]
    pub selector: Option<String>,

    /// Write the distilled playbook to an explicit file path (.toml or .json).
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Output format for stdout (`json` or `toml`).
    #[arg(long, value_enum, default_value_t = DistillOutputFormat::Json)]
    pub format: DistillOutputFormat,

    /// Do not save the distilled playbook to the local Rung 0 store.
    #[arg(long)]
    pub no_save: bool,

    /// Immediately replay the distilled playbook over pure HTTP/2 to verify it.
    #[arg(long)]
    pub replay: bool,

    /// Distill from an offline JSON capture file instead of launching a browser.
    #[arg(long, value_name = "PATH")]
    pub from_capture: Option<PathBuf>,

    /// Override the distilled playbook store directory (default: RUSTSCRAPLING_DISTILL_DIR).
    #[arg(long, value_name = "DIR")]
    pub distill_dir: Option<PathBuf>,

    /// Request timeout in seconds.
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,

    /// Bypass environment proxy settings during replay.
    #[arg(long)]
    pub direct: bool,

    /// Explicit Obscura or Chrome executable path for live browser capture.
    #[arg(long, value_name = "PATH")]
    pub browser_path: Option<PathBuf>,

    /// Connect to an existing CDP WebSocket endpoint for live browser capture.
    #[arg(long, value_name = "WS_URL")]
    pub cdp_url: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum DistillAction {
    /// List stored distilled API playbooks eligible for Ladder Rung 0.
    List {
        #[arg(long, value_name = "DIR")]
        distill_dir: Option<PathBuf>,
    },
    /// Show a stored distilled API playbook by ID or host.
    Show {
        /// Playbook ID or host name.
        target: String,
        #[arg(long, value_enum, default_value_t = DistillOutputFormat::Json)]
        format: DistillOutputFormat,
        #[arg(long, value_name = "DIR")]
        distill_dir: Option<PathBuf>,
    },
    /// Replay a stored distilled API playbook directly over pure HTTP/2 (Rung 0).
    Replay {
        /// Target page URL (matched automatically) or stored playbook ID.
        target: String,
        /// Explicit page URL when `target` is a playbook ID.
        #[arg(long, value_name = "URL")]
        page_url: Option<String>,
        #[arg(long, value_name = "DIR")]
        distill_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 20)]
        timeout: u64,
        #[arg(long)]
        direct: bool,
    },
    /// Remove a stored distilled API playbook by ID or host.
    Remove {
        /// Playbook ID or host name.
        target: String,
        #[arg(long, value_name = "DIR")]
        distill_dir: Option<PathBuf>,
    },
}

struct ParsedFixture {
    page_url: Option<String>,
    rendered_html: Option<String>,
    rendered_text: String,
    exchanges: Vec<CapturedExchange>,
}

fn parse_capture_fixture(raw: &str) -> Result<ParsedFixture, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid JSON capture fixture: {e}"))?;
    let page_url = val
        .get("page_url")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let rendered_html = val
        .get("rendered_html")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let rendered_text = val
        .get("rendered_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let exchanges: Vec<CapturedExchange> = match val.get("exchanges") {
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|e| format!("invalid exchanges array in capture fixture: {e}"))?,
        None => Vec::new(),
    };
    Ok(ParsedFixture {
        page_url,
        rendered_html,
        rendered_text,
        exchanges,
    })
}

pub fn run(args: DistillArgs) -> Result<(), String> {
    if let Some(action) = args.action {
        return match action {
            DistillAction::List { distill_dir } => run_list(distill_dir),
            DistillAction::Show {
                target,
                format,
                distill_dir,
            } => run_show(&target, format, distill_dir),
            DistillAction::Replay {
                target,
                page_url,
                distill_dir,
                timeout,
                direct,
            } => run_replay(&target, page_url.as_deref(), distill_dir, timeout, direct),
            DistillAction::Remove {
                target,
                distill_dir,
            } => run_remove(&target, distill_dir),
        };
    }

    let store = open_store(args.distill_dir.clone());
    let (page_url, rendered_html, rendered_text, exchanges) =
        if let Some(capture_path) = &args.from_capture {
            load_capture_fixture(capture_path, args.url.as_deref())?
        } else {
            let url = args.url.as_deref().ok_or_else(|| {
                "missing URL: run `rscr distill <URL>` or `rscr distill list`".to_owned()
            })?;
            capture_live_browser(
                url,
                args.timeout,
                args.browser_path.as_ref(),
                args.cdp_url.as_deref(),
            )?
        };

    let selector_text = if let Some(sel) = args.selector.as_deref() {
        rendered_html
            .as_deref()
            .and_then(|html| extract_selector_text(html, sel))
    } else {
        None
    };

    let plain_text = if !rendered_text.trim().is_empty() {
        rendered_text
    } else if let Some(html) = rendered_html.as_deref() {
        extract_visible_text(html)
    } else {
        String::new()
    };

    let options = DistillOptions {
        query: args.query.clone(),
        selector_text,
        ..DistillOptions::default()
    };

    let result = distill_from_exchanges(&page_url, &plain_text, &exchanges, &options)
        .map_err(|e| e.to_string())?;

    let saved_path = if !args.no_save {
        Some(store.save(&result.playbook).map_err(|e| e.to_string())?)
    } else {
        None
    };

    if let Some(out_path) = &args.out {
        result
            .playbook
            .save_to_file(out_path)
            .map_err(|e| e.to_string())?;
    }

    let replay_summary = if args.replay {
        let replay = replay_playbook_sync(&result.playbook, &page_url, args.timeout, args.direct)?;
        Some(json!({
            "ok": true,
            "endpoint_url": replay.endpoint_url,
            "status": replay.response.status,
            "elapsed_ms": replay.elapsed_ms,
            "text_chars": replay.text_chars,
            "via": replay.response.source.as_ref().map(|s| s.via.as_str()).unwrap_or("distilled_api"),
        }))
    } else {
        None
    };

    match args.format {
        DistillOutputFormat::Toml => {
            let toml_out = result
                .playbook
                .to_toml_string()
                .map_err(|e| e.to_string())?;
            println!("{toml_out}");
        }
        DistillOutputFormat::Json => {
            let payload = json!({
                "schema_version": 1,
                "ok": true,
                "playbook": result.playbook,
                "saved_path": saved_path.map(|p| p.display().to_string()),
                "out_path": args.out.map(|p| p.display().to_string()),
                "stats": {
                    "total_exchanges": result.total_exchanges,
                    "considered_json_exchanges": result.considered_json_exchanges,
                    "candidate_count": result.candidates.len(),
                    "redacted_secrets_count": result.redacted_secrets_count,
                },
                "candidates": result.candidates,
                "replay": replay_summary,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("serializing distill result: {e}"))?
            );
        }
    }
    Ok(())
}

fn open_store(dir: Option<PathBuf>) -> DistillStore {
    match dir {
        Some(d) => DistillStore::new(d),
        None => DistillStore::open_default(),
    }
}

fn run_list(distill_dir: Option<PathBuf>) -> Result<(), String> {
    let store = open_store(distill_dir);
    let playbooks = store.list().map_err(|e| e.to_string())?;
    let payload = json!({
        "schema_version": 1,
        "store_dir": store.dir().display().to_string(),
        "count": playbooks.len(),
        "playbooks": playbooks,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serializing distill list: {e}"))?
    );
    Ok(())
}

fn run_show(
    target: &str,
    format: DistillOutputFormat,
    distill_dir: Option<PathBuf>,
) -> Result<(), String> {
    let store = open_store(distill_dir);
    let Some(pb) = store.get(target).map_err(|e| e.to_string())? else {
        return Err(format!("distilled playbook '{target}' not found"));
    };
    match format {
        DistillOutputFormat::Toml => {
            println!("{}", pb.to_toml_string().map_err(|e| e.to_string())?);
        }
        DistillOutputFormat::Json => {
            println!("{}", pb.to_json_pretty().map_err(|e| e.to_string())?);
        }
    }
    Ok(())
}

fn run_replay(
    target: &str,
    page_url_opt: Option<&str>,
    distill_dir: Option<PathBuf>,
    timeout: u64,
    direct: bool,
) -> Result<(), String> {
    let store = open_store(distill_dir);
    let (playbook, page_url) = if target.starts_with("http://") || target.starts_with("https://") {
        let pb = store
            .find_active_for_url(target)
            .ok_or_else(|| format!("no active distilled playbook matched '{target}'"))?;
        (pb, target.to_owned())
    } else {
        let pb = store
            .get(target)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("distilled playbook '{target}' not found"))?;
        let url = page_url_opt
            .map(str::to_owned)
            .unwrap_or_else(|| pb.source_page_url.clone());
        (pb, url)
    };

    let replay = replay_playbook_sync(&playbook, &page_url, timeout, direct)?;
    let _ = store.record_success(&playbook.id);
    let body_text = String::from_utf8_lossy(&replay.response.body).to_string();
    let payload = json!({
        "schema_version": 1,
        "ok": true,
        "playbook_id": replay.playbook_id,
        "page_url": page_url,
        "endpoint_url": replay.endpoint_url,
        "status": replay.response.status,
        "protocol": replay.response.protocol,
        "via": replay.response.source.as_ref().map(|s| s.via.as_str()).unwrap_or("distilled_api"),
        "elapsed_ms": replay.elapsed_ms,
        "text_chars": replay.text_chars,
        "html": body_text,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serializing replay result: {e}"))?
    );
    Ok(())
}

fn run_remove(target: &str, distill_dir: Option<PathBuf>) -> Result<(), String> {
    let store = open_store(distill_dir);
    let removed = store.remove(target).map_err(|e| e.to_string())?;
    let payload = json!({
        "schema_version": 1,
        "ok": removed,
        "removed": removed,
        "target": target,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serializing remove result: {e}"))?
    );
    if !removed {
        return Err(format!("distilled playbook '{target}' not found"));
    }
    Ok(())
}

fn load_capture_fixture(
    path: &PathBuf,
    url_override: Option<&str>,
) -> Result<(String, Option<String>, String, Vec<CapturedExchange>), String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("reading capture file '{}': {e}", path.display()))?;
    let fixture = parse_capture_fixture(&raw)?;
    let page_url = url_override
        .map(str::to_owned)
        .or(fixture.page_url)
        .ok_or_else(|| "capture file missing page_url and no URL argument provided".to_owned())?;
    Ok((
        page_url,
        fixture.rendered_html,
        fixture.rendered_text,
        fixture.exchanges,
    ))
}

fn capture_live_browser(
    url: &str,
    timeout_s: u64,
    browser_path: Option<&PathBuf>,
    cdp_url: Option<&str>,
) -> Result<(String, Option<String>, String, Vec<CapturedExchange>), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("creating tokio runtime: {e}"))?;

    rt.block_on(async {
        let client = if let Some(ws) = cdp_url {
            BrowserClient::connect(ws)
                .await
                .map_err(|e| format!("connecting to CDP endpoint '{ws}': {e}"))?
        } else {
            let exe = browser_path
                .cloned()
                .or_else(obscura_executable)
                .or_else(installed_chrome)
                .ok_or_else(|| {
                    "no browser executable found; install obscura/chrome or pass --browser-path / --cdp-url"
                        .to_owned()
                })?;
            let launch_opts = LaunchOptions::new(exe);
            BrowserClient::launch(launch_opts)
                .await
                .map_err(|e| format!("launching browser for distill capture: {e}"))?
        };

        let get_opts = BrowserGetOptions {
            capture_network: true,
            navigation_timeout: Duration::from_secs(timeout_s),
            ..BrowserGetOptions::default()
        };
        let resp = client
            .get(url, get_opts)
            .await
            .map_err(|e| format!("browser capture failed for '{url}': {e}"))?;

        let exchanges: Vec<CapturedExchange> = resp
            .network
            .into_iter()
            .map(network_record_to_exchange)
            .collect();
        let text = extract_visible_text(&resp.body);
        Ok((resp.final_url, Some(resp.body), text, exchanges))
    })
}

fn network_record_to_exchange(rec: NetworkRecord) -> CapturedExchange {
    let url = rec.filter_url().to_owned();
    CapturedExchange {
        url,
        method: rec.method.unwrap_or_else(|| "GET".to_owned()),
        status: rec.status,
        resource_type: rec.resource_type,
        mime_type: rec.mime_type,
        request_headers: rec.request_headers,
        request_body: rec.request_body,
        response_headers: rec.headers,
        response_body: rec.body,
        cookie_names: Vec::new(),
    }
}

fn replay_playbook_sync(
    playbook: &DistilledPlaybook,
    page_url: &str,
    timeout_s: u64,
    direct: bool,
) -> Result<rustscrapling_fetch::DistillReplayOutput, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("creating tokio runtime: {e}"))?;
    rt.block_on(async {
        let http = HttpClient::new(HttpOptions {
            timeout: Duration::from_secs(timeout_s),
            direct,
            ..HttpOptions::default()
        })
        .map_err(|e| format!("initializing HTTP client for replay: {}", e.message))?;
        let rate_limiter = HostRateController::new(AimdConfig::default());
        let empty_headers = std::collections::BTreeMap::new();
        execute_distilled_playbook(&http, &rate_limiter, playbook, page_url, &empty_headers)
            .await
            .map_err(|e| e.to_string())
    })
}

fn collect_dom_text(dom: &rustscrapling_dom::Dom, id: rustscrapling_dom::NodeId, out: &mut String) {
    if let Some(t) = dom.text(id) {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(trimmed);
        }
    }
    for &child in dom.children(id) {
        collect_dom_text(dom, child, out);
    }
}

fn extract_visible_text(html: &str) -> String {
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return String::new();
    };
    let mut out = String::new();
    collect_dom_text(&dom, dom.root, &mut out);
    out
}

fn extract_selector_text(html: &str, selector: &str) -> Option<String> {
    let dom = parse_html(html, &Html5Options::default()).ok()?;
    let matches = css(&dom, dom.root, selector).ok()?;
    let mut parts = Vec::new();
    for sel in matches {
        match sel {
            Selection::Element(id) => {
                let mut t = String::new();
                collect_dom_text(&dom, id, &mut t);
                if !t.trim().is_empty() {
                    parts.push(t);
                }
            }
            Selection::Text(t) => {
                if !t.trim().is_empty() {
                    parts.push(t);
                }
            }
        }
    }
    let joined = parts.join("\n");
    if joined.trim().is_empty() {
        None
    } else {
        Some(joined)
    }
}
