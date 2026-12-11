//! `rustscrapling extract get|post|put|delete|fetch URL OUTPUT_FILE`: the
//! upstream `scrapling extract` command group (Scrapling v0.5 `cli.py`).
//!
//! The page is fetched through the same MCP executor as `rustscrapling mcp`
//! (`make_request`, or `browser_open` + `browser_fetch` + `close_session`
//! for `fetch`) and written like upstream `Convertor.write_content_to_file`:
//! the output extension selects HTML/Markdown/text, `--css-selector` keeps all
//! matches, `--ai-targeted` selects main content only, chunks are joined
//! with a blank line for Markdown. The file is written only after success.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use rustscrapling_mcp::RustScraplingMcp;
use serde_json::{json, Map, Value};

use crate::curl::{parse_cookie_string, parse_header_lines, upsert};
use crate::logging;

/// Resolve upstream's `--x/--no-x` flag pairs: the later one wins (clap
/// `overrides_with`), otherwise the default.
fn pair(on: bool, off: bool, default: bool) -> bool {
    if off {
        false
    } else if on {
        true
    } else {
        default
    }
}

#[derive(Args)]
pub struct ExtractArgs {
    #[command(subcommand)]
    command: ExtractCommand,
}

#[derive(Subcommand)]
enum ExtractCommand {
    /// Perform a GET request and save the content to a file (.html/.md/.txt).
    Get(HttpArgs),
    /// Perform a POST request and save the content to a file (.html/.md/.txt).
    Post(HttpArgs),
    /// Perform a PUT request and save the content to a file (.html/.md/.txt).
    Put(HttpArgs),
    /// Perform a DELETE request and save the content to a file (.html/.md/.txt).
    Delete(HttpArgs),
    /// Fetch with the stealth browser and save the content (.html/.md/.txt).
    Fetch(BrowserArgs),
}

#[derive(Args)]
struct HttpArgs {
    url: String,
    /// Output file path (.html/.md/.txt). May also be passed via `-o`/`--output`.
    output_file: Option<PathBuf>,
    /// Output file path (.html/.md/.txt); conflicts with positional OUTPUT_FILE.
    #[arg(short = 'o', long = "output", value_name = "OUTPUT_FILE")]
    output: Option<PathBuf>,
    /// Extract only main content and sanitize hidden elements for AI consumption.
    #[arg(long)]
    ai_targeted: bool,
    /// Use stealthy browser headers (default: true).
    #[arg(long, overrides_with = "no_stealthy_headers")]
    stealthy_headers: bool,
    #[arg(long, overrides_with = "stealthy_headers")]
    no_stealthy_headers: bool,
    /// Browser to impersonate; a comma-separated list picks one at random.
    #[arg(long)]
    impersonate: Option<String>,
    /// Verify TLS certificates (default: true).
    #[arg(long, overrides_with = "no_verify")]
    verify: bool,
    #[arg(long, overrides_with = "verify")]
    no_verify: bool,
    /// Follow redirects (default: true).
    #[arg(long, overrides_with = "no_follow_redirects")]
    follow_redirects: bool,
    #[arg(long, overrides_with = "follow_redirects")]
    no_follow_redirects: bool,
    /// Query parameter "key=value" (repeatable).
    #[arg(short = 'p', long = "params")]
    params: Vec<String>,
    /// CSS selector; all matches are kept.
    #[arg(short = 's', long)]
    css_selector: Option<String>,
    /// Proxy URL, e.g. http://user:pass@host:port.
    #[arg(long)]
    proxy: Option<String>,
    /// Request timeout in seconds.
    #[arg(long, default_value_t = 30)]
    timeout: u64,
    /// Cookies "name1=value1; name2=value2".
    #[arg(long)]
    cookies: Option<String>,
    /// HTTP header "Key: Value" (repeatable).
    #[arg(short = 'H', long = "headers")]
    headers: Vec<String>,
    /// JSON request body (POST/PUT only).
    #[arg(short = 'j', long)]
    json: Option<String>,
    /// Form data request body, e.g. "a=1&b=2" (POST/PUT only).
    #[arg(short = 'd', long)]
    data: Option<String>,
}

#[derive(Args)]
struct BrowserArgs {
    url: String,
    /// Output file path (.html/.md/.txt). May also be passed via `-o`/`--output`.
    output_file: Option<PathBuf>,
    /// Output file path (.html/.md/.txt); conflicts with positional OUTPUT_FILE.
    #[arg(short = 'o', long = "output", value_name = "OUTPUT_FILE")]
    output: Option<PathBuf>,
    #[arg(long)]
    ai_targeted: bool,
    /// Browser executable (falls back to SCRAPLING_EXECUTABLE_PATH).
    #[arg(long)]
    executable_path: Option<String>,
    /// Extra header "Key: Value" (repeatable).
    #[arg(short = 'H', long = "extra-headers")]
    extra_headers: Vec<String>,
    #[arg(long)]
    proxy: Option<String>,
    #[arg(long, overrides_with = "no_real_chrome")]
    real_chrome: bool,
    #[arg(long, overrides_with = "real_chrome")]
    no_real_chrome: bool,
    #[arg(long)]
    locale: Option<String>,
    #[arg(long)]
    wait_selector: Option<String>,
    #[arg(short = 's', long)]
    css_selector: Option<String>,
    /// Extra wait after page load, in milliseconds.
    #[arg(long, default_value_t = 0)]
    wait: u64,
    /// Timeout in milliseconds.
    #[arg(long, default_value_t = 30000)]
    timeout: u64,
    #[arg(long, overrides_with = "no_pierce_shadow")]
    pierce_shadow: bool,
    #[arg(long, overrides_with = "pierce_shadow")]
    no_pierce_shadow: bool,
    #[arg(long, overrides_with = "no_network_idle")]
    network_idle: bool,
    #[arg(long, overrides_with = "network_idle")]
    no_network_idle: bool,
    #[arg(long, overrides_with = "enable_resources")]
    disable_resources: bool,
    #[arg(long, overrides_with = "disable_resources")]
    enable_resources: bool,
    #[arg(long, overrides_with = "no_headless")]
    headless: bool,
    #[arg(long, overrides_with = "headless")]
    no_headless: bool,
    /// Route DNS through Cloudflare's DoH (a Chromium launch flag).
    #[arg(long, overrides_with = "no_dns_over_https")]
    dns_over_https: bool,
    #[arg(long, overrides_with = "dns_over_https")]
    no_dns_over_https: bool,
    /// JavaScript file run in every page of this session before the page's own
    /// scripts (upstream `init_script`). An absolute path.
    #[arg(long, value_name = "PATH")]
    init_script: Option<std::path::PathBuf>,
    /// Block requests to known ad and tracker domains (default: false).
    #[arg(long, overrides_with = "no_block_ads")]
    block_ads: bool,
    #[arg(long, overrides_with = "block_ads")]
    no_block_ads: bool,
    #[arg(long, overrides_with = "allow_webrtc")]
    block_webrtc: bool,
    #[arg(long, overrides_with = "block_webrtc")]
    allow_webrtc: bool,
    /// Solve Cloudflare challenges (default: False).
    #[arg(long, overrides_with = "no_solve_cloudflare")]
    solve_cloudflare: bool,
    #[arg(long, overrides_with = "solve_cloudflare")]
    no_solve_cloudflare: bool,
    #[arg(long, overrides_with = "block_webgl")]
    allow_webgl: bool,
    #[arg(long, overrides_with = "allow_webgl")]
    block_webgl: bool,
    #[arg(long, overrides_with = "show_canvas")]
    hide_canvas: bool,
    #[arg(long, overrides_with = "hide_canvas")]
    show_canvas: bool,
    /// Launch Chrome with `--no-sandbox` (unsafe; only for root or containers without a usable sandbox).
    #[arg(long)]
    chrome_no_sandbox: bool,
}

fn error(kind: &str, message: impl Into<String>, hint: &str) -> String {
    json!({"schema_version":1,"error":{"kind":kind,"message":message.into(),"hint":hint}})
        .to_string()
}

/// Upstream `write_content_to_file` extension check and format mapping.
fn format_for(path: &Path) -> Result<(&'static str, &'static str), String> {
    let name = path.to_string_lossy();
    if name.ends_with(".md") {
        Ok(("markdown", "\n\n"))
    } else if name.ends_with(".html") {
        Ok(("html", ""))
    } else if name.ends_with(".txt") {
        Ok(("text", ""))
    } else {
        Err(error(
            "invalid_arguments",
            "Unknown file type: filename must end with '.md', '.html', or '.txt'",
            "Choose an output file ending in .md, .html or .txt",
        ))
    }
}

/// Resolve the output path from either the positional `OUTPUT_FILE` or
/// `-o`/`--output`, rejecting both together or neither with a typed
/// `invalid_arguments` error.
fn resolve_output_file(
    positional: Option<&PathBuf>,
    flag: Option<&PathBuf>,
    subcmd: &str,
) -> Result<PathBuf, String> {
    match (positional, flag) {
        (Some(pos), Some(opt)) => Err(error(
            "invalid_arguments",
            format!(
                "Output file specified both positionally ('{}') and via -o/--output ('{}')",
                pos.display(),
                opt.display()
            ),
            &format!(
                "Pass either a positional output file (`rustscrapling extract {subcmd} <URL> <OUTPUT_FILE>`) or `-o <OUTPUT_FILE>`, not both"
            ),
        )),
        (Some(path), None) | (None, Some(path)) => Ok(path.clone()),
        (None, None) => Err(error(
            "invalid_arguments",
            format!("Missing output file for `extract {subcmd}`"),
            &format!(
                "Usage: rustscrapling extract {subcmd} <URL> <OUTPUT_FILE> (or `rustscrapling extract {subcmd} <URL> -o <OUTPUT_FILE>`)"
            ),
        )),
    }
}

/// Format a `clap` argument parse error for `extract` as a structured
/// `invalid_arguments` JSON error so `error_meta::format_cli_error` can attach
/// `suggested_command` and exit with `rc=2`.
pub fn format_parse_error(err: &clap::Error, raw_args: &[std::ffi::OsString]) -> String {
    let raw_message = err.to_string();
    let summary: Vec<&str> = raw_message
        .lines()
        .take_while(|line| {
            let trimmed = line.trim();
            !trimmed.starts_with("Usage:") && !trimmed.starts_with("For more information")
        })
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let message = if summary.is_empty() {
        "invalid extract arguments".to_owned()
    } else {
        let joined = summary.join(" ");
        joined.strip_prefix("error: ").unwrap_or(&joined).to_owned()
    };
    let subcmd = raw_args
        .get(2)
        .and_then(|s| s.to_str())
        .filter(|s| matches!(*s, "get" | "post" | "put" | "delete" | "fetch"));
    let hint = match subcmd {
        Some(sub) => format!(
            "Usage: rustscrapling extract {sub} <URL> <OUTPUT_FILE> (or `rustscrapling extract {sub} <URL> -o <OUTPUT_FILE>`)"
        ),
        None => "Specify a subcommand (get, post, put, delete, fetch): `rustscrapling extract get <URL> <OUTPUT_FILE>` or `rustscrapling extract get <URL> -o <OUTPUT_FILE>`".to_owned(),
    };
    error("invalid_arguments", message, &hint)
}

fn object(pairs: Vec<(String, String)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect::<Map<_, _>>(),
    )
}

fn http_arguments(
    method: &str,
    args: &HttpArgs,
    format: &str,
) -> Result<Map<String, Value>, String> {
    let invalid = |message: String| error("invalid_arguments", message, "See --help");
    let (mut headers, mut cookies) = parse_header_lines(&args.headers, true).map_err(invalid)?;
    if let Some(raw) = &args.cookies {
        for (key, value) in parse_cookie_string(raw) {
            upsert(&mut cookies, key, value);
        }
    }
    // Upstream forwards the parsed value as `json` whatever its type, so `-j 0`
    // or `-j false` still reach the request. The pinned MCP `make_request`
    // schema types `json` as object|array|null, so a scalar body travels
    // already-serialized through `data` with the JSON content type, which is
    // the same request upstream sends.
    let mut json_body = None;
    let mut scalar_json = None;
    if let Some(raw) = &args.json {
        let value: Value = serde_json::from_str(raw)
            .map_err(|e| invalid(format!("Invalid JSON data '{raw}': {e}")))?;
        match value {
            Value::Null => {}
            container @ (Value::Object(_) | Value::Array(_)) => json_body = Some(container),
            scalar => {
                if !headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                {
                    headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
                }
                scalar_json = Some(scalar.to_string());
            }
        }
    }
    let mut params = Vec::new();
    for param in &args.params {
        if let Some((key, value)) = param.split_once('=') {
            params.push((key.to_owned(), value.to_owned()));
        }
    }
    let mut map = Map::new();
    map.insert("url".into(), json!(args.url));
    map.insert("method".into(), json!(method));
    map.insert("extraction_type".into(), json!(format));
    map.insert("main_content_only".into(), json!(args.ai_targeted));
    if let Some(selector) = &args.css_selector {
        map.insert("css_selector".into(), json!(selector));
    }
    if !headers.is_empty() {
        map.insert("headers".into(), object(headers));
    }
    if !cookies.is_empty() {
        map.insert("cookies".into(), object(cookies));
    }
    if !params.is_empty() {
        map.insert("params".into(), object(params));
    }
    if let Some(value) = json_body {
        map.insert("json".into(), value);
    }
    if let Some(data) = &args.data {
        map.insert("data".into(), json!(data));
    }
    if let Some(body) = scalar_json {
        // A scalar `-j` wins over `-d`, as upstream's json/data precedence does.
        map.insert("data".into(), json!(body));
    }
    if let Some(impersonate) = &args.impersonate {
        let value = if impersonate.contains(',') {
            json!(impersonate.split(',').map(str::trim).collect::<Vec<_>>())
        } else {
            json!(impersonate)
        };
        map.insert("impersonate".into(), value);
    }
    if let Some(proxy) = &args.proxy {
        map.insert("proxy".into(), json!(proxy));
    }
    map.insert("timeout".into(), json!(args.timeout));
    map.insert(
        "follow_redirects".into(),
        json!(pair(args.follow_redirects, args.no_follow_redirects, true)),
    );
    map.insert(
        "verify".into(),
        json!(pair(args.verify, args.no_verify, true)),
    );
    map.insert(
        "stealthy_headers".into(),
        json!(pair(args.stealthy_headers, args.no_stealthy_headers, true)),
    );
    Ok(map)
}

async fn call(server: &RustScraplingMcp, tool: &str, args: Value) -> Result<Value, String> {
    let Value::Object(arguments) = args else {
        return Err(error(
            "internal",
            "arguments must be an object",
            "Report a bug",
        ));
    };
    let result = server
        .execute_tool(tool, arguments)
        .await
        .map_err(|e| error("internal", e.to_string(), "Report a bug"))?;
    if result.is_error == Some(true) {
        let text = serde_json::to_value(&result.content)
            .ok()
            .and_then(|content| content[0]["text"].as_str().map(str::to_owned))
            .unwrap_or_default();
        // The executor already returns a typed {"error": {...}} document.
        return Err(match serde_json::from_str::<Value>(&text) {
            Ok(mut value) if value.get("error").is_some() => {
                value["schema_version"] = json!(1);
                value.to_string()
            }
            _ => error("fetch", text, "Check the URL and options"),
        });
    }
    Ok(result.structured_content.unwrap_or(Value::Null))
}

async fn fetch_browser(args: &BrowserArgs, format: &str) -> Result<Value, String> {
    let block_ads = pair(args.block_ads, args.no_block_ads, false);
    let (extra_headers, _) = parse_header_lines(&args.extra_headers, false)
        .map_err(|e| error("invalid_arguments", e, "See --help"))?;
    // Upstream `--dns-over-https` is a Chromium launch flag, not a fetcher
    // argument (`_base.py`), and the pinned MCP catalog has no field for it:
    // the option travels as a launch setting of the server this command owns.
    // `--init-script` is a session keyword upstream's MCP catalog excludes for
    // the same reason (`StealthFetchParams` has no field), so it travels the
    // same way.
    let init_script = match &args.init_script {
        Some(path) => Some(rustscrapling_browser::InitScript::from_path(path).map_err(
            |refusal| {
                error(
                    "invalid_arguments",
                    refusal.to_string(),
                    "Pass --init-script an absolute path to a readable JavaScript file",
                )
            },
        )?),
        None => None,
    };
    let server = RustScraplingMcp::with_backend(std::sync::Arc::new(
        crate::policy::mcp_backend()
            .with_dns_over_https(pair(args.dns_over_https, args.no_dns_over_https, false))
            .with_init_script(init_script),
    ));
    let no_sandbox = args.chrome_no_sandbox || rustscrapling_browser::chrome_no_sandbox_from_env();
    let mut open = json!({
        "session_id": "extract",
        "headless": pair(args.headless, args.no_headless, true),
        "real_chrome": pair(args.real_chrome, args.no_real_chrome, false),
        "block_webrtc": pair(args.block_webrtc, args.allow_webrtc, false),
        "allow_webgl": pair(args.allow_webgl, args.block_webgl, true),
        "hide_canvas": pair(args.hide_canvas, args.show_canvas, false),
    });
    if no_sandbox {
        open["no_sandbox"] = json!(true);
    }
    if let Some(path) = args.executable_path.clone().or_else(|| {
        std::env::var("SCRAPLING_EXECUTABLE_PATH")
            .ok()
            .filter(|p| !p.is_empty())
    }) {
        open["executable_path"] = json!(path);
    }
    if let Some(locale) = &args.locale {
        open["locale"] = json!(locale);
    }
    if let Some(proxy) = &args.proxy {
        open["proxy"] = json!(proxy);
    }
    call(&server, "browser_open", open).await?;
    let mut fetch = json!({
        "session_id": "extract",
        "url": args.url,
        "extraction_type": format,
        "main_content_only": args.ai_targeted,
        "timeout": args.timeout,
        "network_idle": pair(args.network_idle, args.no_network_idle, false),
        "disable_resources": pair(args.disable_resources, args.enable_resources, false),
        "pierce_shadow": pair(args.pierce_shadow, args.no_pierce_shadow, false),
        // Upstream `extract fetch` forwards `--solve-cloudflare` to
        // `StealthyFetcher`, which runs `_cloudflare_solver` after the page is
        // stable and raises the request timeout to 60 s. The floor is applied by
        // the executor (`validate::fetch_timeout_ms`), and the solver itself is
        // the browser crate's `cloudflare::solve_cloudflare`, so the flag only
        // has to reach `browser_fetch`.
        "solve_cloudflare": pair(args.solve_cloudflare, args.no_solve_cloudflare, false),
    });
    if args.wait > 0 {
        fetch["wait"] = json!(args.wait);
    }
    if let Some(selector) = &args.wait_selector {
        fetch["wait_selector"] = json!(selector);
    }
    if let Some(selector) = &args.css_selector {
        fetch["css_selector"] = json!(selector);
    }
    if !extra_headers.is_empty() {
        fetch["extra_headers"] = object(extra_headers);
    }
    // Upstream `__build_browser_kwargs` passes `block_ads` to the fetcher, whose
    // config unions `blocked_domains` with the built-in list
    // (`PlaywrightConfig.__post_init__`); the fetch call receives the union.
    if block_ads {
        let domains = rustscrapling_browser::resolve_blocked_domains(None, true);
        fetch["blocked_domains"] = json!(domains);
    }
    let result = call(&server, "browser_fetch", fetch).await;
    let _ = call(&server, "close_session", json!({"session_id": "extract"})).await;
    result
}

pub fn run(args: ExtractArgs) -> Result<(), String> {
    let output = match &args.command {
        ExtractCommand::Get(a) => {
            resolve_output_file(a.output_file.as_ref(), a.output.as_ref(), "get")?
        }
        ExtractCommand::Post(a) => {
            resolve_output_file(a.output_file.as_ref(), a.output.as_ref(), "post")?
        }
        ExtractCommand::Put(a) => {
            resolve_output_file(a.output_file.as_ref(), a.output.as_ref(), "put")?
        }
        ExtractCommand::Delete(a) => {
            resolve_output_file(a.output_file.as_ref(), a.output.as_ref(), "delete")?
        }
        ExtractCommand::Fetch(a) => {
            resolve_output_file(a.output_file.as_ref(), a.output.as_ref(), "fetch")?
        }
    };
    let (format, separator) = format_for(&output)?;
    if let ExtractCommand::Get(a) | ExtractCommand::Delete(a) = &args.command {
        if a.json.is_some() || a.data.is_some() {
            return Err(error(
                "invalid_arguments",
                "--json/--data are only accepted by `extract post` and `extract put`",
                "Use extract post or extract put to send a body",
            ));
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| error("runtime", e.to_string(), "Retry"))?;
    let document = runtime.block_on(async {
        match &args.command {
            ExtractCommand::Get(a) => {
                call(
                    &crate::policy::mcp_server(),
                    "make_request",
                    Value::Object(http_arguments("GET", a, format)?),
                )
                .await
            }
            ExtractCommand::Delete(a) => {
                call(
                    &crate::policy::mcp_server(),
                    "make_request",
                    Value::Object(http_arguments("DELETE", a, format)?),
                )
                .await
            }
            ExtractCommand::Post(a) => {
                call(
                    &crate::policy::mcp_server(),
                    "make_request",
                    Value::Object(http_arguments("POST", a, format)?),
                )
                .await
            }
            ExtractCommand::Put(a) => {
                call(
                    &crate::policy::mcp_server(),
                    "make_request",
                    Value::Object(http_arguments("PUT", a, format)?),
                )
                .await
            }
            ExtractCommand::Fetch(a) => fetch_browser(a, format).await,
        }
    })?;
    let chunks: Vec<&str> = document["content"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|c| !c.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let text = chunks.join(separator);
    let status = document["status"]
        .as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .filter(|&s| s != 0)
        .unwrap_or(200);
    let url = document["url"].as_str().unwrap_or("");
    let (method, tier, has_css_selector) = match &args.command {
        ExtractCommand::Get(a) => (
            "GET",
            rustscrapling_fetch::FetchTier::Http,
            a.css_selector.is_some(),
        ),
        ExtractCommand::Post(a) => (
            "POST",
            rustscrapling_fetch::FetchTier::Http,
            a.css_selector.is_some(),
        ),
        ExtractCommand::Put(a) => (
            "PUT",
            rustscrapling_fetch::FetchTier::Http,
            a.css_selector.is_some(),
        ),
        ExtractCommand::Delete(a) => (
            "DELETE",
            rustscrapling_fetch::FetchTier::Http,
            a.css_selector.is_some(),
        ),
        ExtractCommand::Fetch(a) => (
            "GET",
            rustscrapling_fetch::FetchTier::Browser,
            a.css_selector.is_some(),
        ),
    };
    crate::network::validate_extracted_content(
        method,
        status,
        &text,
        format,
        tier,
        url,
        has_css_selector,
    )?;
    let path = if output.is_absolute() {
        output
    } else {
        std::env::current_dir()
            .map_err(|e| error("io", e.to_string(), "Check the working directory"))?
            .join(output)
    };
    std::fs::write(&path, &text).map_err(|e| {
        error(
            "io",
            format!("writing {}: {e}", path.display()),
            "Check the output path",
        )
    })?;
    let mut receipt = json!({
        "schema_version": 1,
        "saved_to": path.to_string_lossy(),
        "format": format,
        "chars": text.chars().count(),
        "status": document["status"],
        "url": document["url"]
    });
    if let Some(warnings) = document.get("warnings") {
        receipt["warnings"] = warnings.clone();
    }
    println!("{receipt}");
    // Upstream `__Request_and_Save`: log.info(f"Content successfully saved to '{output_path}'")
    logging::log(
        logging::Level::Info,
        format!("Content successfully saved to '{}'", path.display()),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn resolve_output_file_accepts_positional_or_flag_and_rejects_conflict_or_missing() {
        let pos = PathBuf::from("a.html");
        let flag = PathBuf::from("b.html");

        assert_eq!(
            resolve_output_file(Some(&pos), None, "get").unwrap(),
            PathBuf::from("a.html")
        );
        assert_eq!(
            resolve_output_file(None, Some(&flag), "get").unwrap(),
            PathBuf::from("b.html")
        );

        let conflict: Value =
            serde_json::from_str(&resolve_output_file(Some(&pos), Some(&flag), "get").unwrap_err())
                .unwrap();
        assert_eq!(conflict["error"]["kind"], "invalid_arguments");
        assert!(conflict["error"]["message"]
            .as_str()
            .unwrap()
            .contains("both"));
        assert!(conflict["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("extract get <URL> <OUTPUT_FILE>"));

        let missing: Value =
            serde_json::from_str(&resolve_output_file(None, None, "fetch").unwrap_err()).unwrap();
        assert_eq!(missing["error"]["kind"], "invalid_arguments");
        assert!(missing["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("extract fetch <URL> <OUTPUT_FILE>"));
    }

    #[test]
    fn format_parse_error_emits_usage_hint_for_missing_or_known_subcommand() {
        let cmd = clap::Command::new("rustscrapling").subcommand(
            clap::Command::new("extract")
                .subcommand_required(true)
                .subcommand(
                    clap::Command::new("get")
                        .arg(clap::Arg::new("url").value_name("URL").required(true)),
                ),
        );

        let err = cmd
            .clone()
            .try_get_matches_from([
                "rustscrapling",
                "extract",
                "https://example.com",
                "-o",
                "a.html",
            ])
            .unwrap_err();
        let raw_args: Vec<OsString> = [
            "rustscrapling",
            "extract",
            "https://example.com",
            "-o",
            "a.html",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let doc: Value = serde_json::from_str(&format_parse_error(&err, &raw_args)).unwrap();
        assert_eq!(doc["error"]["kind"], "invalid_arguments");
        assert!(doc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("https://example.com"));
        assert!(doc["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("rustscrapling extract get <URL> <OUTPUT_FILE>"));

        let missing_url_err = cmd
            .try_get_matches_from(["rustscrapling", "extract", "get"])
            .unwrap_err();
        let raw_get: Vec<OsString> = ["rustscrapling", "extract", "get"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let doc_get: Value =
            serde_json::from_str(&format_parse_error(&missing_url_err, &raw_get)).unwrap();
        assert_eq!(doc_get["error"]["kind"], "invalid_arguments");
        assert!(doc_get["error"]["message"]
            .as_str()
            .unwrap()
            .contains("<URL>"));
        assert!(doc_get["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("rustscrapling extract get <URL> <OUTPUT_FILE>"));
    }
}
