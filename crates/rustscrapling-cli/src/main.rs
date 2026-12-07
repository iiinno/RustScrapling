//! The `rustscrapling` command line tool (Plan section 7.1).
//! Stage 2 adds the local selection commands: select, similar, relocate.
//! Fetching commands arrive with the fetch crates in later stages.

mod auth;
mod browser_adapter;
mod crawler;
mod curl;
mod daemon;
mod extract;
mod install;
mod limitbreak;
mod logging;
mod network;
mod open_browser;
mod policy;
mod research;
mod sessions;
mod shell;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use rustscrapling_adaptive::{
    append_audit_log, find_similar, relocate, relocate_with_report, RelocateAuditEntry,
    RelocateDecision, SqliteStorage,
};
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::libxml_backend::{parse_html as parse_libxml, CompatOptions};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_select::css::css;
use rustscrapling_select::generate::{
    generate_css_selector, generate_full_css_selector, generate_full_xpath_selector,
    generate_xpath_selector,
};
use rustscrapling_select::text_search::{
    find_by_regex, find_by_text, FindByRegexOpts, FindByTextOpts,
};
use rustscrapling_select::xpath::xpath;
use rustscrapling_select::Selection;
use serde_json::json;

#[derive(Clone, Copy, ValueEnum)]
enum OutputFormat {
    Json,
    Ndjson,
    Text,
    Md,
    Html,
}

#[derive(Args)]
struct OutputOptions {
    /// Output format; JSON is the default for agents.
    #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
    format: OutputFormat,
    /// Save full results to a file; print a small JSON receipt to stdout.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Maximum number of characters printed to stdout (excluding file output).
    #[arg(long)]
    max_chars: Option<usize>,
}

/// Upstream `scrapling mcp` options.
#[derive(Args)]
struct McpArgs {
    /// Serve the streamable-http transport instead of stdio.
    #[arg(long)]
    http: bool,
    /// Host to bind with --http ('0.0.0.0' accepts network connections).
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Port to bind with --http.
    #[arg(long, default_value_t = 8000)]
    port: u16,
    /// Chromium-compatible browser for the browser tools.
    #[arg(long)]
    executable_path: Option<String>,
    /// Require `Authorization: Bearer <token>` (--http only). SCRAPLING_MCP_AUTH_TOKEN
    /// keeps it out of the process list.
    #[arg(long)]
    auth_token: Option<String>,
    /// Enable DNS-rebinding protection for this host, e.g. 'mcp.example.com:8000' (repeatable).
    #[arg(long = "allowed-host")]
    allowed_host: Vec<String>,
    /// Serve --http without authentication (not recommended).
    #[arg(long)]
    no_auth: bool,
    /// On a non-loopback --host, also let tools fetch loopback/private
    /// addresses (refused by default to prevent SSRF into the local network).
    #[arg(long)]
    allow_private_network: bool,
    /// Internal host name or address that tools may fetch on a non-loopback
    /// --host (repeatable).
    #[arg(long = "allow-internal-host")]
    allow_internal_host: Vec<String>,
    /// Launch Chrome with `--no-sandbox` (unsafe; only for root or containers without a usable sandbox).
    #[arg(long)]
    chrome_no_sandbox: bool,
    #[command(flatten)]
    limitbreak: limitbreak::LimitBreakArgs,
}

fn run_mcp(args: McpArgs) -> Result<(), String> {
    let lb = args.limitbreak.resolve()?;
    let typed = |kind: &str, message: String, hint: &str| {
        json!({"schema_version":1,"error":{"kind":kind,"message":message,"hint":hint}}).to_string()
    };
    if let Some(path) = &args.executable_path {
        // The browser tools read this as the server-wide default executable.
        std::env::set_var("SCRAPLING_EXECUTABLE_PATH", path);
    }
    let token = args.auth_token.clone().or_else(|| {
        std::env::var(rustscrapling_mcp::http_transport::MCP_AUTH_TOKEN_ENV)
            .ok()
            .filter(|t| !t.is_empty())
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| {
            typed(
                "runtime",
                "Tokio runtime initialization failed".into(),
                "Retry",
            )
        })?;
    let exposed = args.http
        && !matches!(
            args.host.as_str(),
            "127.0.0.1" | "localhost" | "::1" | "[::1]"
        );
    let policy = policy::mcp_policy(rustscrapling_mcp::NetworkPolicy {
        block_private: exposed && !args.allow_private_network,
        allowed_internal_hosts: args.allow_internal_host.clone(),
    });
    let server = rustscrapling_mcp::RustScraplingMcp::with_backend(std::sync::Arc::new(
        rustscrapling_mcp::RuntimeBackend::with_policy(policy)
            .with_limitbreak(lb)
            .with_chrome_no_sandbox(args.chrome_no_sandbox),
    ));
    if !args.http {
        if token.is_some() {
            eprintln!("WARNING: The authentication token only applies to the streamable-http transport, so it's ignored with stdio.");
        }
        return runtime
            .block_on(rustscrapling_mcp::serve_stdio(server))
            .map_err(|e| typed("mcp", e.to_string(), "Check the MCP client"));
    }
    let options = rustscrapling_mcp::http_transport::HttpServeOptions {
        host: args.host,
        port: args.port,
        auth_token: token,
        allowed_hosts: args.allowed_host,
        allow_unauthenticated: args.no_auth,
    };
    rustscrapling_mcp::http_transport::check_auth_policy(&options).map_err(|message| {
        typed(
            "invalid_arguments",
            message,
            "Pass --auth-token or --no-auth",
        )
    })?;
    runtime
        .block_on(rustscrapling_mcp::http_transport::serve_http(
            server,
            options,
            |address| {
                eprintln!("MCP streamable-http server listening on http://{address}/mcp");
            },
        ))
        .map_err(|message| typed("mcp", message, "Check the host and port"))
}

const ROOT_HELP_TEMPLATE: &str = "\
RustScrapling ({version}) — fast, single-binary web fetcher & extractor for humans and AI agents

Usage: rustscrapling <COMMAND> [OPTIONS]
Alias: rscr <COMMAND> [OPTIONS]  (installed alongside rustscrapling)

Start here:
  rustscrapling auto https://example.com --format md
  rustscrapling auto https://example.com --out page.json --max-chars 4000

Fetch (recommended default: auto):
  auto          Fetch a page: start with fast HTTP and escalate to browser/WAF tier if needed
  get           Fetch a page via plain HTTP only (fastest; no browser)
  fetch         Render a JavaScript-heavy page in the headless browser (Obscura by default)
  stealth       Render a page using the browser stealth path
  post          Send an HTTP POST request with optional --data body
  put           Send an HTTP PUT request with optional --data body
  delete        Send an HTTP DELETE request

Extract & Select (invisible prompt-injection text is stripped automatically):
  md            Convert a local HTML file or URL into clean article Markdown / JSON
  extract       Fetch a page and write HTML, Markdown, or text directly to a file
  scrape        Return Firecrawl v1 /scrape-compatible JSON for a URL
  select        Extract elements from a local HTML file (or stdin '-') via CSS, XPath, text, or regex
  similar       Find sibling elements similar to one matched by --css or --xpath
  relocate      Re-find an element saved with --id after the site's HTML structure changed
  selector-gen  Generate stable CSS and XPath selectors for a matched element

Crawl & Research:
  research      Search the web, fetch top results concurrently, deduplicate, and emit cited Markdown/JSONL
  crawl         Crawl a site from a bounded, resumable TOML spec (NDJSON/JSON/CSV/XML/WARC)
  replay        Deterministically re-extract content from a saved WARC/1.1 archive

Auth, Daemon & Sessions:
  auth          Manage dedicated login browser profiles and explicit per-domain grants
  daemon        Start, stop, or inspect the local daemon (reuses warm sessions & learned tiers)
  session       Open, reuse, or persist named browser/HTTP sessions hosted by the daemon
  network       Search recent upstream requests recorded by the daemon
  learning      Inspect, export, or import per-domain tier learning stats (no URLs or bodies)

AI & Integration:
  mcp           Run the Scrapling-compatible MCP server (16 tools) over stdio or streamable HTTP
  skills        Print the version-matched SKILL.md guide bundled for AI coding agents
  shell         Open the interactive scraping console
  plugin        List, validate, or invoke external plugins and domain playbooks
  vault         Manage encrypted local credentials and access audit logs

Setup & Diagnostics:
  install       Install Obscura (default browser), Chrome for Testing (WAF tier), or both
  doctor        Check installed browsers, shared libraries, and Chrome sandbox health
  help          Print this help or help for a specific subcommand

Options:
{options}
AI agent defaults:
  stdout emits versioned JSON by default; errors are typed JSON on stderr (never fake success).
  Use --out FILE to save full output and print a compact JSON receipt; --max-chars N bounds stdout.
  Run `rustscrapling skills get` to print the bundled SKILL.md for agent system prompts.
";

#[derive(Parser)]
#[command(
    name = "rustscrapling",
    version,
    about = "Fast, single-binary web fetcher & extractor for humans and AI agents",
    help_template = ROOT_HELP_TEMPLATE
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start, stop, or inspect the local daemon (reuses warm sessions and learned tiers).
    Daemon(daemon::DaemonArgs),
    /// Open, reuse, or persist named browser/HTTP sessions hosted by the daemon.
    Session(sessions::SessionArgs),
    /// Run the Scrapling-compatible MCP server (16 tools) over stdio or streamable HTTP.
    Mcp(McpArgs),
    /// Fetch a page and write HTML, Markdown, or text directly to a file.
    Extract(extract::ExtractArgs),
    /// Install Obscura (default browser), Chrome for Testing (WAF tier), or both with SHA-256 verification.
    Install(install::InstallArgs),
    /// Check installed browsers, shared libraries, and Chrome sandbox health.
    Doctor,
    /// Open the interactive scraping console.
    Shell(shell::ShellArgs),
    /// Search recent upstream requests recorded by the daemon.
    Network(sessions::NetworkArgs),
    /// Fetch a page via plain HTTP only and extract clean article content (no browser).
    Get {
        url: String,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// Automatically choose HTTP or a configured CDP browser tier.
    Auto {
        url: String,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// Render a URL in the configured browser.
    Fetch {
        url: String,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// Fetch using the browser's stealth path (no unconditional Runtime.enable).
    Stealth {
        url: String,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// HTTP POST with an optional --data body.
    Post {
        url: String,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// HTTP PUT with an optional --data body.
    Put {
        url: String,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// HTTP DELETE.
    Delete {
        url: String,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// Convert a local HTML file or HTTP URL to a safe article representation.
    Md {
        target: String,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// Follow links according to a bounded TOML crawler specification.
    Crawl(crawler::CrawlArgs),
    /// Print the version-matched SKILL.md guide bundled for AI coding agents.
    Skills {
        #[command(subcommand)]
        action: SkillsAction,
    },
    /// Return Firecrawl v1 /scrape-compatible JSON for a URL.
    Scrape {
        /// Target URL to scrape.
        url: String,
        /// Return main content markdown only (`--only-main-content false` for the whole page).
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        only_main_content: bool,
        /// Direct HTTP without environment proxies.
        #[arg(long)]
        direct: bool,
        /// Request timeout in seconds.
        #[arg(long, default_value_t = 15)]
        timeout: u64,
    },
    /// Search the web, fetch top results concurrently, deduplicate, and emit cited Markdown/JSONL.
    Research(research::ResearchArgs),
    /// Deterministically re-extract content from a saved WARC/1.1 (.warc / .warc.gz) archive.
    Replay {
        /// Path to the WARC/1.1 archive file (.warc or .warc.gz).
        warc: std::path::PathBuf,
        /// Optional research query for BM25 paragraph ranking.
        #[arg(long)]
        query: Option<String>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = research::ResearchFormat::Md)]
        format: research::ResearchFormat,
    },
    /// Inspect, export, or import per-domain tier learning statistics (no URLs or bodies).
    Learning {
        #[command(subcommand)]
        action: LearningAction,
    },
    /// Manage dedicated login browser profiles and explicit per-domain grants.
    Auth {
        #[command(subcommand)]
        action: auth::AuthAction,
    },
    /// Manage encrypted local credentials and access audit logs.
    Vault {
        #[command(subcommand)]
        action: VaultAction,
    },
    /// List, validate, or invoke external plugins and domain playbooks.
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Generate stable CSS and XPath selectors for a matched element.
    SelectorGen {
        target: String,
        /// Select the element used as the reference.
        #[arg(long, conflicts_with = "xpath_expr")]
        css: Option<String>,
        #[arg(long = "xpath")]
        xpath_expr: Option<String>,
        /// Generate complete paths instead of short ID-rooted paths.
        #[arg(long)]
        full: bool,
        /// Use the original libxml2-compatible HTML parser.
        #[arg(long)]
        compat: bool,
        #[command(flatten)]
        output: OutputOptions,
    },
    /// Extract elements from a local HTML file (or stdin '-') via CSS, XPath, text, or regex.
    Select {
        /// HTML file path, or "-" for stdin.
        target: String,
        /// CSS selector.
        #[arg(long, conflicts_with_all = ["xpath_expr", "text", "regex"])]
        css: Option<String>,
        /// XPath expression.
        #[arg(long = "xpath", conflicts_with_all = ["text", "regex"])]
        xpath_expr: Option<String>,
        /// Find elements by their own text.
        #[arg(long, conflicts_with = "regex")]
        text: Option<String>,
        /// Find elements whose own text matches a regex.
        #[arg(long)]
        regex: Option<String>,
        /// Partial text match (with --text).
        #[arg(long)]
        partial: bool,
        /// Return all matches instead of the first (with --text/--regex).
        #[arg(long)]
        all: bool,
        /// Case-sensitive text/regex match.
        #[arg(long)]
        case_sensitive: bool,
        /// Do not clean whitespace before text/regex matching.
        #[arg(long)]
        no_clean: bool,
        /// Parser: "html5" (default) or "compat" (libxml2).
        #[arg(long, default_value = "html5")]
        parser: String,
        /// Use Scrapling-compatible libxml2 parsing.
        #[arg(long, conflicts_with = "parser")]
        compat: bool,
        #[command(flatten)]
        output: OutputOptions,
        /// Adaptive identifier (with --auto-save / --adaptive).
        #[arg(long)]
        id: Option<String>,
        /// Save matched elements under --id for later relocation.
        #[arg(long)]
        auto_save: bool,
        /// If nothing matches, relocate the element saved under --id.
        #[arg(long)]
        adaptive: bool,
        /// Minimum relocation score (percent).
        #[arg(long, default_value_t = 40)]
        percentage: i64,
        /// Adaptive storage file.
        #[arg(long, default_value = "rustscrapling_storage.db")]
        storage_file: String,
        /// Page URL (separates adaptive storage by domain).
        #[arg(long)]
        url: Option<String>,
        /// Minimum calibrated confidence in [0.0, 1.0] when --adaptive relocates an element.
        #[arg(long, default_value_t = 0.0)]
        min_confidence: f64,
        /// Optional JSONL audit log file path for recording adaptive relocation decisions.
        #[arg(long)]
        audit_log: Option<std::path::PathBuf>,
    },
    /// Find elements similar to the one matched by --css/--xpath.
    Similar {
        /// HTML file path, or "-" for stdin.
        target: String,
        /// CSS selector picking the reference element.
        #[arg(long, conflicts_with = "xpath_expr")]
        css: Option<String>,
        /// XPath expression picking the reference element.
        #[arg(long = "xpath")]
        xpath_expr: Option<String>,
        /// Similarity threshold 0..1.
        #[arg(long, default_value_t = 0.2)]
        threshold: f64,
        /// Attributes to ignore when comparing (repeatable).
        #[arg(long = "ignore", default_values_t = ["href".to_string(), "src".to_string()])]
        ignore: Vec<String>,
        /// Also match on element text.
        #[arg(long)]
        match_text: bool,
        /// Parser: "html5" (default) or "compat".
        #[arg(long, default_value = "html5")]
        parser: String,
        /// Use Scrapling-compatible libxml2 parsing.
        #[arg(long, conflicts_with = "parser")]
        compat: bool,
        #[command(flatten)]
        output: OutputOptions,
    },
    /// Relocate an element previously saved under --id.
    Relocate {
        /// HTML file path, or "-" for stdin.
        target: String,
        /// Adaptive identifier.
        #[arg(long)]
        id: String,
        /// Minimum relocation score (percent).
        #[arg(long, default_value_t = 40)]
        percentage: i64,
        /// Adaptive storage file.
        #[arg(long, default_value = "rustscrapling_storage.db")]
        storage_file: String,
        /// Page URL (separates adaptive storage by domain).
        #[arg(long)]
        url: Option<String>,
        /// Parser: "html5" (default) or "compat".
        #[arg(long, default_value = "html5")]
        parser: String,
        /// Use Scrapling-compatible libxml2 parsing.
        #[arg(long, conflicts_with = "parser")]
        compat: bool,
        /// Number of top candidates to return in calibrated report / audit log.
        #[arg(long, default_value_t = 5)]
        top_k: usize,
        /// Minimum calibrated confidence in [0.0, 1.0] required to adopt a match.
        #[arg(long, default_value_t = 0.0)]
        min_confidence: f64,
        /// Optional JSONL audit log file path for recording relocate decisions.
        #[arg(long)]
        audit_log: Option<std::path::PathBuf>,
        /// Output full calibrated report JSON (decision, abstain_reason, top_k, breakdown).
        #[arg(long)]
        report: bool,
        #[command(flatten)]
        output: OutputOptions,
    },
}

#[derive(Subcommand)]
enum VaultAction {
    /// Encrypt and store a credential scoped to a domain or service.
    ///
    /// The secret is read from standard input (or --value-file) and the
    /// passphrase from RUSTSCRAPLING_VAULT_PASSPHRASE (or --passphrase-file),
    /// never from the command line, where `ps` and shell history would keep them.
    Set {
        #[arg(long, default_value = "rustscrapling_vault.json")]
        vault: PathBuf,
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
    /// List stored (scope, key_id) pairs without revealing secret values.
    List {
        #[arg(long, default_value = "rustscrapling_vault.json")]
        vault: PathBuf,
    },
    /// Delete a stored credential.
    Delete {
        #[arg(long, default_value = "rustscrapling_vault.json")]
        vault: PathBuf,
        #[arg(long)]
        audit_log: Option<PathBuf>,
        #[arg(long)]
        scope: String,
        #[arg(long)]
        key_id: String,
    },
}

#[derive(Subcommand)]
enum PluginAction {
    /// List discovered plugins and playbooks.
    List {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Invoke an enabled plugin with a JSON action payload.
    Run {
        #[arg(long)]
        dir: Option<PathBuf>,
        plugin_id: String,
        action: String,
        #[arg(long, default_value = "{}")]
        payload: String,
    },
}

#[derive(Subcommand)]
enum SkillsAction {
    /// Print the version-matched SKILL.md for AI coding agents.
    Get,
}

#[derive(Subcommand)]
enum LearningAction {
    /// Export domain-only tier learning statistics as portable JSON (no URLs or bodies).
    Export {
        #[arg(long, default_value = "rustscrapling_learning.db")]
        db: PathBuf,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Import domain-only tier learning statistics from JSON into the local SQLite store.
    Import {
        #[arg(long, default_value = "rustscrapling_learning.db")]
        db: PathBuf,
        file: PathBuf,
    },
    /// Show learned per-domain tier statistics from the local SQLite store.
    Stats {
        #[arg(long, default_value = "rustscrapling_learning.db")]
        db: PathBuf,
    },
}

/// Drop one trailing newline (`\n` or `\r\n`) that `echo` or an editor added.
fn trim_line_end(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

fn read_secret_line(path: &std::path::Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(trim_line_end)
        .map_err(|e| format!("reading {}: {e}", path.display()))
}

fn load_dom(target: &str, parser: &str) -> Result<Dom, String> {
    let raw = if target == "-" {
        use std::io::Read;
        let mut buf = Vec::new();
        std::io::stdin()
            .take(32 * 1024 * 1024)
            .read_to_end(&mut buf)
            .map_err(|e| format!("reading stdin: {e}"))?;
        buf
    } else if target.starts_with("http://") || target.starts_with("https://") {
        return Err(
            "URL targets arrive with the fetch commands in stage 3; pass a local file for now"
                .into(),
        );
    } else {
        std::fs::read(target).map_err(|e| format!("reading {target}: {e}"))?
    };
    let (content, _) = rustscrapling_http::decode_body_owned(&[], raw, target);
    match parser {
        "compat" => parse_libxml(&content, &CompatOptions::default()),
        "html5" => parse_html5(&content, &Html5Options::default()),
        other => Err(format!("unknown parser '{other}' (compat|html5)")),
    }
}

#[derive(Clone)]
enum ResultItem {
    Element(String),
    Text(String),
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_items(
    command: &str,
    parser: &str,
    items: &[ResultItem],
    truncated: bool,
    format: OutputFormat,
) -> String {
    let out = match format {
        OutputFormat::Json => json!({
            "schema_version": 1,
            "command": command,
            "parser": parser,
            "truncated": truncated,
            "results": items.iter().map(|item| match item {
                ResultItem::Element(path) => json!({"kind": "element", "path": path}),
                ResultItem::Text(value) => json!({"kind": "text", "value": value}),
            }).collect::<Vec<_>>(),
        })
        .to_string(),
        OutputFormat::Ndjson => items
            .iter()
            .map(|item| match item {
                ResultItem::Element(path) => {
                    json!({"schema_version": 1, "kind": "element", "path": path}).to_string()
                }
                ResultItem::Text(value) => {
                    json!({"schema_version": 1, "kind": "text", "value": value}).to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Text => items
            .iter()
            .map(|item| match item {
                ResultItem::Element(path) | ResultItem::Text(path) => path.as_str(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Md => items
            .iter()
            .map(|item| match item {
                ResultItem::Element(path) => format!("- `{}`", path.replace('`', "\\`")),
                ResultItem::Text(value) => format!("- {}", value),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Html => {
            let mut html = String::from("<ul>");
            for item in items {
                let value = match item {
                    ResultItem::Element(path) | ResultItem::Text(path) => path,
                };
                html.push_str("<li>");
                html.push_str(&escape_html(value));
                html.push_str("</li>");
            }
            html.push_str("</ul>");
            html
        }
    };
    format!("{out}\n")
}

fn output_results(
    command: &str,
    parser: &str,
    dom: &Dom,
    ids: &[NodeId],
    texts: &[String],
    opts: &OutputOptions,
) -> Result<(), String> {
    let items: Vec<ResultItem> = ids
        .iter()
        .map(|&id| ResultItem::Element(dom.element_path(id)))
        .chain(texts.iter().cloned().map(ResultItem::Text))
        .collect();
    let full = render_items(command, parser, &items, false, opts.format);
    if let Some(file) = &opts.out {
        std::fs::write(file, &full).map_err(|e| format!("writing {}: {e}", file.display()))?;
        println!(
            "{}",
            json!({
                "schema_version": 1,
                "command": command,
                "saved_to": file.to_string_lossy(),
                "chars": full.chars().count(),
                "headings": [],
            })
        );
        return Ok(());
    }

    let content = match opts.max_chars {
        None => full,
        Some(limit) if full.chars().count() <= limit => full,
        Some(limit) => {
            // Keep JSON/NDJSON records intact. Find the longest prefix of
            // results that fits; never slice in the middle of UTF-8 or JSON.
            let mut low = 0;
            let mut high = items.len();
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                if render_items(command, parser, &items[..mid], true, opts.format)
                    .chars()
                    .count()
                    <= limit
                {
                    low = mid;
                } else {
                    high = mid - 1;
                }
            }
            let shortened = render_items(command, parser, &items[..low], true, opts.format);
            if shortened.chars().count() > limit {
                return Err(format!(
                    "--max-chars {limit} is too small for the output envelope"
                ));
            }
            shortened
        }
    };
    print!("{content}");
    Ok(())
}

fn element_ids(selections: Vec<Selection>) -> Vec<NodeId> {
    selections
        .into_iter()
        .filter_map(|s| match s {
            Selection::Element(id) => Some(id),
            Selection::Text(_) => None,
        })
        .collect()
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    match cli.command {
        Command::Daemon(args) => daemon::run(args),
        Command::Session(args) => sessions::run_session(args),
        Command::Mcp(args) => run_mcp(args),
        Command::Network(args) => sessions::run_network(args),
        Command::Shell(args) => shell::run(args),
        Command::Install(args) => install::run(args),
        Command::Doctor => install::run_doctor(),
        Command::Extract(args) => extract::run(args),
        Command::Get { url, options } => network::run_request("GET", &url, &options),
        Command::Auto { url, options } => {
            network::run_tier(&url, &options, rustscrapling_fetch::FetchTier::Auto)
        }
        Command::Fetch { url, options } => {
            network::run_tier(&url, &options, rustscrapling_fetch::FetchTier::Browser)
        }
        Command::Stealth { url, options } => {
            network::run_tier(&url, &options, rustscrapling_fetch::FetchTier::Browser)
        }
        Command::Post { url, options } => network::run_request("POST", &url, &options),
        Command::Put { url, options } => network::run_request("PUT", &url, &options),
        Command::Delete { url, options } => network::run_request("DELETE", &url, &options),
        Command::Md { target, options } => network::run_markdown(&target, &options),
        Command::Crawl(args) => crawler::run(args),
        Command::Skills { action } => match action {
            SkillsAction::Get => {
                let ver = env!("CARGO_PKG_VERSION");
                println!(
                    "---\nname: rustscrapling\nversion: {ver}\ndescription: High-performance Rust web acquisition, provenance extraction, adaptive relocation, and RustXNG research CLI.\n---\n\n# RustScrapling CLI (v{ver})\n\n## Core Acquisition & Extraction\n- `rustscrapling get <URL> --format md|json`\n- `rustscrapling auto <URL>`\n- `rustscrapling scrape <URL>` (Firecrawl v1 `/scrape` compatible JSON)\n- `rustscrapling crawl <spec.toml> --warc <out.warc.gz>`\n\n## Provenance, Replay & RustXNG Research\n- `rustscrapling research \"<query>\" --provider-url <RUSTXNG_URL> --warc <out.warc.gz>`\n- `rustscrapling replay <file.warc.gz> --format md|jsonl`\n\n## Adaptive Selection & Calibration\n- `rustscrapling select <HTML> --css <SEL> --id <ID> --auto-save`\n- `rustscrapling relocate <HTML> --id <ID> --report --min-confidence 0.5 --audit-log audit.jsonl`\n\n## Tier Learning, Vault & Plugins\n- `rustscrapling learning export|import|stats`\n- `rustscrapling vault set|list|delete`\n- `rustscrapling plugin list|run`\n- `rustscrapling mcp`"
                );
                Ok(())
            }
        },
        Command::Scrape {
            url,
            only_main_content,
            direct,
            timeout,
        } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("creating runtime: {e}"))?;
            rt.block_on(async move {
                let mut options = rustscrapling_http::HttpOptions {
                    direct,
                    timeout: std::time::Duration::from_secs(timeout),
                    ..Default::default()
                };
                policy::guard_http(&mut options);
                let http = rustscrapling_http::HttpClient::new(options)
                    .map_err(|e| format!("http init: {e}"))?;
                let resp = http
                    .get(url.clone())
                    .await
                    .map_err(|e| format!("scrape failed: {e}"))?;
                // Validate bot checks, HTTP status, empty bodies, and charset
                // through the same shared gate as `get`/`fetch`/`auto` before
                // serializing output.
                let input = rustscrapling_fetch::ContentInput::from(&resp);
                let content_language = input.header("content-language").map(str::to_owned);
                let decoded = network::validate_and_extract(input, None)?;
                let extracted = match decoded.extracted {
                    Some(page) => page,
                    None => rustscrapling_extract::extract(
                        &decoded.source,
                        rustscrapling_extract::ExtractOptions {
                            page_url: Some(&resp.final_url),
                            query: None,
                            content_language: content_language.as_deref(),
                        },
                    )?,
                };
                let md = if only_main_content {
                    extracted.markdown
                } else {
                    rustscrapling_extract::markdown(&decoded.source)?
                };
                let payload = json!({
                    "success": (200..300).contains(&resp.status),
                    "data": {
                        "markdown": md,
                        "html": extracted.html,
                        "metadata": {
                            "title": extracted.metadata.title,
                            "description": extracted.metadata.description,
                            "author": extracted.metadata.author,
                            "language": extracted.metadata.language,
                            "sourceURL": resp.final_url,
                            "statusCode": resp.status,
                        }
                    }
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|e| format!("serializing scrape JSON: {e}"))?
                );
                Ok(())
            })
        }
        Command::Research(args) => research::run(args),
        Command::Replay {
            warc,
            query,
            format,
        } => {
            // Decode each record the way the live fetch did, so replay of a
            // Shift_JIS page yields the same text instead of mojibake.
            let docs =
                rustscrapling_extract::replay_warc_provenance(&warc, query.as_deref(), |rec| {
                    rustscrapling_fetch::ContentInput::new(
                        rec.status,
                        &rec.headers,
                        &rec.body,
                        rustscrapling_fetch::FetchTier::Http,
                        &rec.target_uri,
                    )
                    .decode_source()
                    .map_err(|e| format!("{}: {}: {}", rec.target_uri, e.kind.as_str(), e.message))
                })?;
            for doc in docs {
                match format {
                    research::ResearchFormat::Jsonl => print!("{}", doc.to_jsonl()?),
                    research::ResearchFormat::Md => println!("{}", doc.to_footnote_markdown()),
                }
            }
            Ok(())
        }
        Command::Vault { action } => match action {
            VaultAction::Set {
                vault,
                audit_log,
                scope,
                key_id,
                value_file,
                passphrase_file,
            } => {
                let pass = match passphrase_file {
                    Some(path) => read_secret_line(&path)?,
                    None => std::env::var("RUSTSCRAPLING_VAULT_PASSPHRASE").map_err(|_| {
                        "passphrase required via RUSTSCRAPLING_VAULT_PASSPHRASE or --passphrase-file"
                            .to_string()
                    })?,
                };
                let value = match value_file {
                    Some(path) => read_secret_line(&path)?,
                    None => {
                        use std::io::Read;
                        let mut raw = String::new();
                        std::io::stdin()
                            .read_to_string(&mut raw)
                            .map_err(|e| format!("reading the secret from standard input: {e}"))?;
                        trim_line_end(raw)
                    }
                };
                if value.is_empty() {
                    return Err("the secret to store is empty".into());
                }
                let v = rustscrapling_fetch::LocalVault::new(rustscrapling_fetch::VaultConfig {
                    vault_path: vault,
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
                let v = rustscrapling_fetch::LocalVault::new(
                    rustscrapling_fetch::VaultConfig::new(vault),
                );
                let keys = v.list_keys()?;
                println!("{}", json!({"schema_version": 1, "entries": keys}));
                Ok(())
            }
            VaultAction::Delete {
                vault,
                audit_log,
                scope,
                key_id,
            } => {
                let v = rustscrapling_fetch::LocalVault::new(rustscrapling_fetch::VaultConfig {
                    vault_path: vault,
                    audit_log_path: audit_log,
                });
                let deleted = v.delete_secret(&scope, &key_id)?;
                println!("{}", json!({"schema_version": 1, "deleted": deleted}));
                Ok(())
            }
        },
        Command::Plugin { action } => match action {
            PluginAction::List { dir } => {
                let reg = match dir {
                    Some(d) => rustscrapling_fetch::PluginRegistry::load_from_dir(&d)?,
                    None => rustscrapling_fetch::PluginRegistry::discover_default()?,
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "schema_version": 1,
                        "plugins": reg.plugins,
                        "playbooks": reg.playbooks,
                    }))
                    .map_err(|e| format!("serializing plugin list: {e}"))?
                );
                Ok(())
            }
            PluginAction::Run {
                dir,
                plugin_id,
                action,
                payload,
            } => {
                let reg = match dir {
                    Some(d) => rustscrapling_fetch::PluginRegistry::load_from_dir(&d)?,
                    None => rustscrapling_fetch::PluginRegistry::discover_default()?,
                };
                let val: serde_json::Value = serde_json::from_str(&payload)
                    .map_err(|e| format!("invalid payload JSON: {e}"))?;
                let resp = reg.invoke_plugin(
                    &plugin_id,
                    &rustscrapling_fetch::PluginRequest::new(action, val),
                )?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&resp)
                        .map_err(|e| format!("serializing plugin response: {e}"))?
                );
                Ok(())
            }
        },
        Command::Auth { action } => auth::run(action),
        Command::Learning { action } => match action {
            LearningAction::Export { db, out } => {
                let store = rustscrapling_fetch::LearningStore::open(&db)?;
                let json = store.export_json()?;
                if let Some(path) = out {
                    std::fs::write(&path, &json)
                        .map_err(|e| format!("writing {}: {e}", path.display()))?;
                } else {
                    println!("{json}");
                }
                Ok(())
            }
            LearningAction::Import { db, file } => {
                let raw = std::fs::read_to_string(&file)
                    .map_err(|e| format!("reading {}: {e}", file.display()))?;
                let store = rustscrapling_fetch::LearningStore::open(&db)?;
                let count = store.import_json(&raw)?;
                println!(
                    "{}",
                    json!({"schema_version": 1, "imported_records": count})
                );
                Ok(())
            }
            LearningAction::Stats { db } => {
                let store = rustscrapling_fetch::LearningStore::open(&db)?;
                let mut report: serde_json::Value = serde_json::from_str(&store.export_json()?)
                    .map_err(|e| format!("reading learning export: {e}"))?;
                // A daemon database also holds the daemon's own routes (#42).
                let routes = rustscrapling_daemon::learned_routes(&db)?;
                if !routes.is_empty() {
                    report["daemon_routes"] = routes
                        .into_iter()
                        .map(|(host, tier, expires_in_s)| {
                            (host, json!({"tier": tier, "expires_in_s": expires_in_s}))
                        })
                        .collect::<serde_json::Map<_, _>>()
                        .into();
                }
                let bandit_arms = store.contextual_domain_summaries(
                    &rustscrapling_fetch::learning::RewardConfig::default(),
                )?;
                if !bandit_arms.is_empty() {
                    report["bandit_arms"] = serde_json::to_value(&bandit_arms)
                        .map_err(|e| format!("serializing bandit arm summaries: {e}"))?;
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .map_err(|e| format!("writing learning stats: {e}"))?
                );
                Ok(())
            }
        },
        Command::SelectorGen {
            target,
            css: css_expr,
            xpath_expr,
            full,
            compat,
            output,
        } => {
            let parser = if compat { "compat" } else { "html5" };
            let dom = load_dom(&target, parser)?;
            let root = dom
                .document_element()
                .ok_or("document has no root element")?;
            let matches = if let Some(expr) = css_expr {
                css(&dom, root, &expr).map_err(|e| e.to_string())?
            } else if let Some(expr) = xpath_expr {
                xpath(&dom, root, &expr, &[]).map_err(|e| e.to_string())?
            } else {
                return Err("selector-gen requires --css or --xpath".into());
            };
            let selected = element_ids(matches)
                .into_iter()
                .next()
                .ok_or("reference element not found")?;
            let css = if full {
                generate_full_css_selector(&dom, selected)
            } else {
                generate_css_selector(&dom, selected)
            }
            .map_err(|e| e.to_string())?;
            let xpath = if full {
                generate_full_xpath_selector(&dom, selected)
            } else {
                generate_xpath_selector(&dom, selected)
            }
            .map_err(|e| e.to_string())?;
            let value = json!({"schema_version":1,"command":"selector-gen", "parser":parser,
                "path":dom.element_path(selected),"css":css,"xpath":xpath});
            let serialized = match output.format {
                OutputFormat::Json | OutputFormat::Ndjson => value.to_string(),
                OutputFormat::Text => format!("CSS: {}\nXPath: {}", css, xpath),
                OutputFormat::Md => format!("- CSS: `{}`\n- XPath: `{}`", css, xpath),
                OutputFormat::Html => format!(
                    "<code>{}</code><code>{}</code>",
                    escape_html(&css),
                    escape_html(&xpath)
                ),
            };
            let data = format!("{serialized}\n");
            if let Some(path) = output.out {
                std::fs::write(&path, &data)
                    .map_err(|e| format!("writing {}: {e}", path.display()))?;
                println!(
                    "{}",
                    json!({"schema_version":1,"saved_to":path.to_string_lossy(),"chars":data.chars().count(),"headings":[]})
                );
            } else if output
                .max_chars
                .is_some_and(|max| data.chars().count() > max)
            {
                return Err(
                    "--max-chars too small for generated selector output; use --out".into(),
                );
            } else {
                print!("{data}");
            }
            Ok(())
        }
        Command::Select {
            target,
            css: css_expr,
            xpath_expr,
            text,
            regex,
            partial,
            all,
            case_sensitive,
            no_clean,
            parser,
            compat,
            output,
            id,
            auto_save,
            adaptive,
            percentage,
            storage_file,
            url,
            min_confidence,
            audit_log,
        } => {
            let parser = if compat { "compat" } else { parser.as_str() };
            let dom = load_dom(&target, parser)?;
            let root = dom
                .document_element()
                .ok_or("document has no root element")?;
            let mut results: Vec<NodeId> = Vec::new();
            let mut texts: Vec<String> = Vec::new();
            if let Some(expr) = &css_expr {
                for sel in css(&dom, root, expr).map_err(|e| e.to_string())? {
                    match sel {
                        Selection::Element(id) => results.push(id),
                        Selection::Text(t) => texts.push(t),
                    }
                }
            } else if let Some(expr) = &xpath_expr {
                for sel in xpath(&dom, root, expr, &[]).map_err(|e| e.to_string())? {
                    match sel {
                        Selection::Element(id) => results.push(id),
                        Selection::Text(t) => texts.push(t),
                    }
                }
            } else if let Some(text) = &text {
                results = find_by_text(
                    &dom,
                    root,
                    text,
                    FindByTextOpts {
                        first_match: !all,
                        partial,
                        case_sensitive,
                        clean_match: !no_clean,
                    },
                );
            } else if let Some(pattern) = &regex {
                results = find_by_regex(
                    &dom,
                    root,
                    pattern,
                    FindByRegexOpts {
                        first_match: !all,
                        case_sensitive,
                        clean_match: !no_clean,
                    },
                )
                .map_err(|e| format!("invalid regex: {e}"))?;
            } else {
                return Err("one of --css, --xpath, --text, --regex is required".into());
            }

            let storage = if id.is_some() && (auto_save || adaptive) {
                Some(
                    SqliteStorage::open(&storage_file, url.as_deref())
                        .map_err(|e| format!("opening storage: {e}"))?,
                )
            } else {
                None
            };
            if let (Some(storage), Some(id)) = (&storage, &id) {
                if adaptive && results.is_empty() {
                    if let Some(dict) = storage
                        .retrieve(id)
                        .map_err(|e| format!("retrieving from storage: {e}"))?
                    {
                        let use_calibrated = min_confidence > 0.0;
                        if use_calibrated || audit_log.is_some() {
                            let rep = relocate_with_report(
                                &dom,
                                root,
                                &dict,
                                percentage,
                                5,
                                min_confidence,
                            );
                            if let Some(log_path) = audit_log.as_deref() {
                                let entry = RelocateAuditEntry {
                                    timestamp_unix_ms: RelocateAuditEntry::now_unix_ms(),
                                    target_id: id.clone(),
                                    url: url.clone(),
                                    decision: rep.decision,
                                    threshold_percentage: rep.threshold_percentage,
                                    min_confidence: rep.min_confidence,
                                    abstain_reason: rep.abstain_reason.clone(),
                                    selected_paths: rep
                                        .selected
                                        .iter()
                                        .map(|c| c.element_path.clone())
                                        .collect(),
                                    top_k: rep.top_k.clone(),
                                };
                                append_audit_log(log_path, &entry)?;
                            }
                            if use_calibrated {
                                if rep.decision == RelocateDecision::Adopted {
                                    results = rep.selected.iter().map(|c| c.node_id).collect();
                                }
                            } else {
                                results = relocate(&dom, root, &dict, percentage);
                            }
                        } else {
                            results = relocate(&dom, root, &dict, percentage);
                        }
                    }
                }
                if auto_save {
                    for &el in &results {
                        storage
                            .save_element(&dom, el, id)
                            .map_err(|e| format!("saving to storage: {e}"))?;
                    }
                }
            }
            output_results("select", parser, &dom, &results, &texts, &output)?;
            Ok(())
        }
        Command::Similar {
            target,
            css: css_expr,
            xpath_expr,
            threshold,
            ignore,
            match_text,
            parser,
            compat,
            output,
        } => {
            let parser = if compat { "compat" } else { parser.as_str() };
            let dom = load_dom(&target, parser)?;
            let root = dom
                .document_element()
                .ok_or("document has no root element")?;
            let base = if let Some(expr) = &css_expr {
                element_ids(css(&dom, root, expr).map_err(|e| e.to_string())?)
                    .into_iter()
                    .next()
            } else if let Some(expr) = &xpath_expr {
                element_ids(xpath(&dom, root, expr, &[]).map_err(|e| e.to_string())?)
                    .into_iter()
                    .next()
            } else {
                return Err("one of --css or --xpath is required".into());
            }
            .ok_or("reference element not found")?;
            let ignore_refs: Vec<&str> = ignore.iter().map(|s| s.as_str()).collect();
            let found = find_similar(&dom, base, threshold, &ignore_refs, match_text);
            output_results("similar", parser, &dom, &found, &[], &output)?;
            Ok(())
        }
        Command::Relocate {
            target,
            id,
            percentage,
            storage_file,
            url,
            parser,
            compat,
            top_k,
            min_confidence,
            audit_log,
            report: report_mode,
            output,
        } => {
            let parser = if compat { "compat" } else { parser.as_str() };
            let dom = load_dom(&target, parser)?;
            let root = dom
                .document_element()
                .ok_or("document has no root element")?;
            let storage = SqliteStorage::open(&storage_file, url.as_deref())
                .map_err(|e| format!("opening storage: {e}"))?;
            let dict = storage
                .retrieve(&id)
                .map_err(|e| format!("retrieving from storage: {e}"))?
                .ok_or_else(|| format!("no element saved under id '{id}'"))?;
            let use_calibrated = report_mode || min_confidence > 0.0;
            if use_calibrated || audit_log.is_some() {
                let rep =
                    relocate_with_report(&dom, root, &dict, percentage, top_k, min_confidence);
                if let Some(log_path) = audit_log.as_deref() {
                    let entry = RelocateAuditEntry {
                        timestamp_unix_ms: RelocateAuditEntry::now_unix_ms(),
                        target_id: id.clone(),
                        url: url.clone(),
                        decision: rep.decision,
                        threshold_percentage: rep.threshold_percentage,
                        min_confidence: rep.min_confidence,
                        abstain_reason: rep.abstain_reason.clone(),
                        selected_paths: rep
                            .selected
                            .iter()
                            .map(|c| c.element_path.clone())
                            .collect(),
                        top_k: rep.top_k.clone(),
                    };
                    append_audit_log(log_path, &entry)?;
                }
                if report_mode {
                    let out_json = serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("serializing relocate report: {e}"))?;
                    println!("{out_json}");
                    return Ok(());
                }
                let found: Vec<_> = if use_calibrated {
                    if rep.decision == RelocateDecision::Adopted {
                        rep.selected.iter().map(|c| c.node_id).collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    relocate(&dom, root, &dict, percentage)
                };
                output_results("relocate", parser, &dom, &found, &[], &output)?;
            } else {
                let found = relocate(&dom, root, &dict, percentage);
                output_results("relocate", parser, &dom, &found, &[], &output)?;
            }
            Ok(())
        }
    }
}

/// Upstream `scrapling` and `scrapling extract` are click groups: invoking one
/// without its subcommand prints the group's help and exits 0. clap exits 2
/// with a usage error instead, so both bare invocations are answered here
/// before parsing.
fn print_help_for_bare_invocation() -> bool {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut command = Cli::command();
    let printed = match args.as_slice() {
        [] => command.print_help().is_ok(),
        [name] if name.to_str() == Some("extract") => command
            .find_subcommand_mut("extract")
            .is_some_and(|extract| extract.print_help().is_ok()),
        _ => false,
    };
    if printed {
        println!();
    }
    printed
}

fn error_details(message: &str) -> (&'static str, &'static str) {
    if message.starts_with("reading ") || message.starts_with("writing ") {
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

fn main() -> ExitCode {
    // A one-shot command that died before its drop could remove a throwaway
    // Chrome profile leaves it behind; reclaiming at startup keeps repeated
    // command runs from accumulating them.
    rustscrapling_daemon::sweep_stale_profiles();
    if print_help_for_bare_invocation() {
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // The acquisition module already returns an error with a typed,
            // versioned envelope. Preserve it rather than double-encoding it.
            if serde_json::from_str::<serde_json::Value>(&e)
                .ok()
                .is_some_and(|value| value.get("error").is_some())
            {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
            let (kind, hint) = error_details(&e);
            eprintln!(
                "{}",
                json!({
                    "schema_version": 1,
                    "error": {"kind": kind, "message": e, "hint": hint}
                })
            );
            ExitCode::FAILURE
        }
    }
}
