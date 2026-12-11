//! The `rustscrapling` command line tool (Plan section 7.1).
//! Stage 2 adds the local selection commands: select, similar, relocate.
//! Fetching commands arrive with the fetch crates in later stages.

mod ai_ergonomics;
mod auth;
mod auth_cdp;
mod batch_explain;
mod browser_adapter;
mod crawler;
mod curl;
mod daemon;
mod dossier;
mod error_meta;
mod extract;
mod fetch_handler;
mod install;
mod limitbreak;
mod logging;
mod map;
mod network;
mod open_browser;
mod output_controls;
mod persona_cmd;
mod policy;
mod research;
mod research_filters;
mod sessions;
mod shell;
mod sources_media;
mod sources_official;
mod sources_reddit;
mod sources_social;
mod sources_x;
mod verify;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use rustscrapling_adaptive::{
    append_audit_log, find_similar, relocate, relocate_with_report, RelocateAuditEntry,
    RelocateDecision, SqliteStorage,
};
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::libxml_backend::{parse_html as parse_libxml, CompatOptions};
use rustscrapling_dom::serialize::outer_html;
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
RustScrapling ({version}) — web fetcher & extractor (alias: rscr)

Usage: rscr <COMMAND> [OPTIONS]

Start here:
  rscr auto <URL> --md                         # HTTP->browser fallback, clean Markdown
  rscr auto <URL> --md -o page.md              # save large page/table + receipt (lines & preview)
  rscr auto <URL> --outline --md               # compact heading TOC (id, ~tok)
  rscr auto <URL> --section <id1,id2> --md     # fetch 1+ sections (comma-separated)
  rscr auto <URL> --query \"<terms>\" --md       # matching passages + headings in 1 turn
  rscr get <URL> --fields url,status,markdown  # compact JSON (no html/text dup)
  printf '%s\\n' U1 U2 | rscr auto --stdin --md # compact batch NDJSON (dedup + error body_excerpt)

Fetch (recommended default: auto):
  auto  get (HTTP)  fetch (browser)  stealth (browser)  post  put  delete

Extract & Select:
  md  extract  scrape  select  similar  relocate  selector-gen

Crawl & Research:
  research  verify  map  dossier  crawl  replay  x  reddit  social  official

Auth, Daemon & Sessions:
  auth  daemon  session  network  learning

AI & Integration:
  mcp  skills  shell  plugin  vault

Setup & Diagnostics:
  install  doctor  persona  help

Options:
{options}
AI agent defaults:
  JSON stdout (`schema_version: 1`); stderr JSON errors include `body_excerpt` on 4xx/5xx.
  Flags: `--md`, `--format json|md|text|html`, `--outline`, `--section Q`, `--query Q`, `--fields K`, `--max-chars N`, `-o FILE`, `--wrap-untrusted`, `--stdin`.
  Exit codes: 0 ok | 1 other | 2 invalid args | 3 transient/retryable | 4 blocked/WAF | 5 auth | 6 empty/render.
  Guide: `rscr skills get --compact`.
";

#[derive(Parser)]
#[command(
    name = "rustscrapling",
    version,
    about = "Fast, single-binary web fetcher & extractor for humans and AI agents",
    help_template = ROOT_HELP_TEMPLATE
)]
struct Cli {
    /// Fail fast instead of waiting for interactive input or browser sign-in.
    #[arg(long, global = true)]
    no_input: bool,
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
    /// Inspect built-in personas and run cross-layer consistency self-checks.
    Persona(persona_cmd::PersonaArgs),
    /// Open the interactive scraping console.
    Shell(shell::ShellArgs),
    /// Search recent upstream requests recorded by the daemon.
    Network(sessions::NetworkArgs),
    /// Fetch a page via plain HTTP only and extract clean article content (no browser).
    Get {
        /// Target URL(s). Optional when --stdin is set; multiple URLs stream NDJSON.
        #[arg(id = "url", value_name = "URL", required_unless_present = "stdin")]
        urls: Vec<String>,
        #[command(flatten)]
        batch: batch_explain::BatchArgs,
        #[command(flatten)]
        explain: batch_explain::ExplainArgs,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// Automatically choose HTTP or a configured CDP browser tier.
    Auto {
        /// Target URL(s). Optional when --stdin is set; multiple URLs stream NDJSON.
        #[arg(id = "url", value_name = "URL", required_unless_present = "stdin")]
        urls: Vec<String>,
        #[command(flatten)]
        batch: batch_explain::BatchArgs,
        #[command(flatten)]
        explain: batch_explain::ExplainArgs,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// Render a URL in the configured browser.
    Fetch {
        url: String,
        #[command(flatten)]
        explain: batch_explain::ExplainArgs,
        #[command(flatten)]
        options: network::RequestOptions,
    },
    /// Fetch using the browser's stealth path (no unconditional Runtime.enable).
    Stealth {
        url: String,
        #[command(flatten)]
        explain: batch_explain::ExplainArgs,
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
    /// Fact-check a claim by collecting supporting, refuting, and primary/newer sources in parallel.
    Verify(verify::VerifyArgs),
    /// Map a site's URLs quickly via llms.txt, sitemaps, feeds, and top-page links (no TOML needed).
    Map(map::MapArgs),
    /// Fetch dozens of URLs concurrently, cluster duplicates, and compress into one cited dossier.
    Dossier(dossier::DossierArgs),
    /// Fetch X (Twitter) posts, comments, profiles, and searches without login via mirror ladders.
    X(sources_x::XArgs),
    /// Fetch Reddit subreddits, search results, and post comments via a login-free mirror ladder.
    Reddit(sources_reddit::RedditArgs),
    /// Fetch Bluesky, Mastodon, Telegram, Hatena Bookmark, Zenn, note, Qiita, and Substack without login.
    Social(sources_social::SocialArgs),
    /// Extract transcripts, chapters, and links from YouTube, Podcast RSS, or subtitle URLs over pure HTTP.
    Media(sources_media::MediaArgs),
    /// Fetch official primary sources (SEC EDGAR, Japan e-Gov laws, World Bank, EDINET, e-Stat) as structured JSON/Markdown/CSV.
    Official(sources_official::OfficialArgs),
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
        /// Omit outer HTML (`html` field) from matched elements in JSON/NDJSON output.
        #[arg(long)]
        no_html: bool,
        /// Maximum characters kept for each matched element's `text` (0 = unlimited).
        #[arg(long, default_value_t = DEFAULT_SELECT_TEXT_MAX_CHARS)]
        text_max_chars: usize,
        /// Maximum characters kept for each matched element's `html` (0 = unlimited).
        #[arg(long, default_value_t = DEFAULT_SELECT_HTML_MAX_CHARS)]
        html_max_chars: usize,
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
    #[command(alias = "print")]
    Get {
        /// Emit a minimal low-token version suited for agent system prompts.
        #[arg(long)]
        compact: bool,
    },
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

const DEFAULT_SELECT_TEXT_MAX_CHARS: usize = 500;
const DEFAULT_SELECT_HTML_MAX_CHARS: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectElementMatch {
    path: String,
    text: String,
    text_truncated: bool,
    html: Option<String>,
    html_truncated: bool,
}

#[derive(Clone, Copy, Debug)]
struct SelectRenderOptions {
    include_html: bool,
    text_max_chars: usize,
    html_max_chars: usize,
}

#[derive(Clone)]
enum ResultItem {
    Element(String),
    SelectElement(SelectElementMatch),
    Text(String),
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (s.to_owned(), false);
    }
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    let truncated = chars.next().is_some();
    (prefix, truncated)
}

fn build_select_element(dom: &Dom, id: NodeId, opts: SelectRenderOptions) -> SelectElementMatch {
    let path = dom.element_path(id);
    let normalized_text = normalize_whitespace(&dom.text_content(id));
    let (text, text_truncated) = truncate_chars(&normalized_text, opts.text_max_chars);
    let (html, html_truncated) = if opts.include_html {
        let raw_html = outer_html(dom, id);
        let (h, trunc) = truncate_chars(&raw_html, opts.html_max_chars);
        (Some(h), trunc)
    } else {
        (None, false)
    };
    SelectElementMatch {
        path,
        text,
        text_truncated,
        html,
        html_truncated,
    }
}

fn select_element_json(m: &SelectElementMatch, include_schema_version: bool) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    if include_schema_version {
        obj.insert("schema_version".to_owned(), json!(1));
    }
    obj.insert("kind".to_owned(), json!("element"));
    obj.insert("path".to_owned(), json!(m.path));
    obj.insert("text".to_owned(), json!(m.text));
    obj.insert(
        "truncated".to_owned(),
        json!(m.text_truncated || m.html_truncated),
    );
    if let Some(html) = &m.html {
        obj.insert("html".to_owned(), json!(html));
    }
    serde_json::Value::Object(obj)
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
                ResultItem::SelectElement(m) => select_element_json(m, false),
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
                ResultItem::SelectElement(m) => select_element_json(m, true).to_string(),
                ResultItem::Text(value) => {
                    json!({"schema_version": 1, "kind": "text", "value": value}).to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Text => items
            .iter()
            .map(|item| match item {
                ResultItem::Element(path) | ResultItem::Text(path) => path.clone(),
                ResultItem::SelectElement(m) => {
                    if m.text.is_empty() {
                        m.path.clone()
                    } else if m.text_truncated {
                        format!("{}\t{}... [truncated]", m.path, m.text)
                    } else {
                        format!("{}\t{}", m.path, m.text)
                    }
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Md => items
            .iter()
            .map(|item| match item {
                ResultItem::Element(path) => format!("- `{}`", path.replace('`', "\\`")),
                ResultItem::SelectElement(m) => {
                    let escaped_path = m.path.replace('`', "\\`");
                    if m.text.is_empty() {
                        format!("- `{escaped_path}`")
                    } else if m.text_truncated {
                        format!("- `{escaped_path}`: {}... [truncated]", m.text)
                    } else {
                        format!("- `{escaped_path}`: {}", m.text)
                    }
                }
                ResultItem::Text(value) => format!("- {}", value),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Html => {
            let mut html = String::from("<ul>");
            for item in items {
                match item {
                    ResultItem::Element(value) | ResultItem::Text(value) => {
                        html.push_str("<li>");
                        html.push_str(&escape_html(value));
                        html.push_str("</li>");
                    }
                    ResultItem::SelectElement(m) => {
                        html.push_str("<li><code>");
                        html.push_str(&escape_html(&m.path));
                        html.push_str("</code>");
                        if !m.text.is_empty() {
                            html.push_str(": ");
                            html.push_str(&escape_html(&m.text));
                            if m.text_truncated {
                                html.push_str("... [truncated]");
                            }
                        }
                        html.push_str("</li>");
                    }
                }
            }
            html.push_str("</ul>");
            html
        }
    };
    format!("{out}\n")
}

fn output_items(
    command: &str,
    parser: &str,
    items: &[ResultItem],
    opts: &OutputOptions,
) -> Result<(), String> {
    let full = render_items(command, parser, items, false, opts.format);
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
    output_items(command, parser, &items, opts)
}

fn output_select_results(
    parser: &str,
    dom: &Dom,
    ids: &[NodeId],
    texts: &[String],
    opts: &OutputOptions,
    select_opts: SelectRenderOptions,
) -> Result<(), String> {
    let items: Vec<ResultItem> = ids
        .iter()
        .map(|&id| ResultItem::SelectElement(build_select_element(dom, id, select_opts)))
        .chain(texts.iter().cloned().map(ResultItem::Text))
        .collect();
    output_items("select", parser, &items, opts)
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
    let args = ai_ergonomics::preprocess_args(std::env::args_os().collect())?;
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(err) => {
            if args.get(1).and_then(|s| s.to_str()) == Some("extract")
                && !matches!(
                    err.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayVersion
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                )
            {
                return Err(extract::format_parse_error(&err, &args));
            }
            err.exit();
        }
    };
    match cli.command {
        Command::Daemon(args) => daemon::run(args),
        Command::Session(args) => sessions::run_session(args),
        Command::Mcp(args) => run_mcp(args),
        Command::Network(args) => sessions::run_network(args),
        Command::Shell(args) => {
            batch_explain::guard_no_input_shell(cli.no_input, args.code.is_some())?;
            shell::run(args)
        }
        Command::Install(args) => install::run(args),
        Command::Doctor => install::run_doctor(),
        Command::Persona(args) => persona_cmd::run(args),
        Command::Extract(args) => extract::run(args),
        Command::Get {
            urls,
            batch,
            explain,
            options,
        } => batch_explain::dispatch_get_or_auto(
            batch_explain::BatchMode::Get,
            urls,
            batch,
            explain,
            &options,
            cli.no_input,
        ),
        Command::Auto {
            urls,
            batch,
            explain,
            options,
        } => batch_explain::dispatch_get_or_auto(
            batch_explain::BatchMode::Auto,
            urls,
            batch,
            explain,
            &options,
            cli.no_input,
        ),
        Command::Fetch {
            url,
            explain,
            options,
        } => batch_explain::dispatch_browser_command(
            batch_explain::ExplainCommand::Fetch,
            &url,
            explain,
            &options,
        ),
        Command::Stealth {
            url,
            explain,
            options,
        } => batch_explain::dispatch_browser_command(
            batch_explain::ExplainCommand::Stealth,
            &url,
            explain,
            &options,
        ),
        Command::Post { url, options } => network::run_request("POST", &url, &options),
        Command::Put { url, options } => network::run_request("PUT", &url, &options),
        Command::Delete { url, options } => network::run_request("DELETE", &url, &options),
        Command::Md { target, options } => network::run_markdown(&target, &options),
        Command::Crawl(args) => crawler::run(args),
        Command::Skills { action } => match action {
            SkillsAction::Get { compact } => {
                println!("{}", ai_ergonomics::render_skill_md(compact));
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
        Command::Verify(args) => verify::run(args, cli.no_input),
        Command::Map(args) => map::run(args),
        Command::Dossier(args) => dossier::run(args, cli.no_input),
        Command::X(args) => sources_x::run(args),
        Command::Reddit(args) => sources_reddit::run(args),
        Command::Social(args) => sources_social::run(args),
        Command::Media(args) => sources_media::run(args),
        Command::Official(args) => sources_official::run(args),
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
                        batch_explain::guard_no_input_stdin(
                            cli.no_input,
                            false,
                            "vault set",
                            "Pass --value-file <PATH> or pipe the secret on stdin",
                        )?;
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
        Command::Auth { action } => auth::run(action, cli.no_input),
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
            no_html,
            text_max_chars,
            html_max_chars,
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
            output_select_results(
                parser,
                &dom,
                &results,
                &texts,
                &output,
                SelectRenderOptions {
                    include_html: !no_html,
                    text_max_chars,
                    html_max_chars,
                },
            )?;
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

fn main() -> ExitCode {
    // A one-shot command that died before its drop could remove a throwaway
    // Chrome profile leaves it behind; reclaiming at startup keeps repeated
    // command runs from accumulating them.
    rustscrapling_daemon::sweep_stale_profiles();
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if ai_ergonomics::maybe_print_help_json(&raw_args, &Cli::command()) {
        return ExitCode::SUCCESS;
    }
    if print_help_for_bare_invocation() {
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let (rendered, exit_code) = error_meta::format_cli_error(&e, &raw_args);
            eprintln!("{rendered}");
            exit_code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_handles_boundaries_utf8_and_zero_limit() {
        assert_eq!(truncate_chars("hello", 5), ("hello".to_owned(), false));
        assert_eq!(truncate_chars("hello!", 5), ("hello".to_owned(), true));
        assert_eq!(
            truncate_chars("日本語テスト", 3),
            ("日本語".to_owned(), true)
        );
        assert_eq!(truncate_chars("日本語", 3), ("日本語".to_owned(), false));
        assert_eq!(
            truncate_chars("日本語テスト", 0),
            ("日本語テスト".to_owned(), false)
        );
    }

    #[test]
    fn normalize_whitespace_collapses_newlines_and_tabs() {
        assert_eq!(
            normalize_whitespace("  Hello\n\t  world \n "),
            "Hello world"
        );
        assert_eq!(normalize_whitespace("   \n\t  "), "");
    }

    #[test]
    fn build_select_element_populates_path_text_html_and_truncation() {
        let html = "<html><body><main><h1 class=\"title\">  Hello\n  世界  </h1><p>abcdefghij</p></main></body></html>";
        let dom = parse_html5(html, &Html5Options::default()).unwrap();
        let root = dom.document_element().unwrap();
        let h1 = element_ids(css(&dom, root, "h1").unwrap())[0];
        let p = element_ids(css(&dom, root, "p").unwrap())[0];

        let full = build_select_element(
            &dom,
            h1,
            SelectRenderOptions {
                include_html: true,
                text_max_chars: 500,
                html_max_chars: 1000,
            },
        );
        assert_eq!(full.path, "/html/body/main/h1");
        assert_eq!(full.text, "Hello 世界");
        assert!(!full.text_truncated);
        assert_eq!(
            full.html.as_deref(),
            Some("<h1 class=\"title\">  Hello\n  世界  </h1>")
        );
        assert!(!full.html_truncated);

        let no_html_truncated = build_select_element(
            &dom,
            p,
            SelectRenderOptions {
                include_html: false,
                text_max_chars: 4,
                html_max_chars: 1000,
            },
        );
        assert_eq!(no_html_truncated.path, "/html/body/main/p");
        assert_eq!(no_html_truncated.text, "abcd");
        assert!(no_html_truncated.text_truncated);
        assert!(no_html_truncated.html.is_none());
        assert!(!no_html_truncated.html_truncated);
    }

    #[test]
    fn render_items_formats_select_element_for_json_ndjson_text_md_and_html() {
        let item = ResultItem::SelectElement(SelectElementMatch {
            path: "/html/body/p".to_owned(),
            text: "abcd".to_owned(),
            text_truncated: true,
            html: Some("<p>abcdefgh</p>".to_owned()),
            html_truncated: false,
        });

        let items = std::slice::from_ref(&item);
        let json_out: serde_json::Value = serde_json::from_str(&render_items(
            "select",
            "html5",
            items,
            false,
            OutputFormat::Json,
        ))
        .unwrap();
        assert_eq!(json_out["results"][0]["kind"], "element");
        assert_eq!(json_out["results"][0]["path"], "/html/body/p");
        assert_eq!(json_out["results"][0]["text"], "abcd");
        assert_eq!(json_out["results"][0]["truncated"], true);
        assert_eq!(json_out["results"][0]["html"], "<p>abcdefgh</p>");

        let ndjson_out: serde_json::Value = serde_json::from_str(
            render_items("select", "html5", items, false, OutputFormat::Ndjson).trim(),
        )
        .unwrap();
        assert_eq!(ndjson_out["schema_version"], 1);
        assert_eq!(ndjson_out["path"], "/html/body/p");
        assert_eq!(ndjson_out["text"], "abcd");
        assert_eq!(ndjson_out["truncated"], true);
        assert_eq!(ndjson_out["html"], "<p>abcdefgh</p>");

        let text_out = render_items("select", "html5", items, false, OutputFormat::Text);
        assert_eq!(text_out, "/html/body/p\tabcd... [truncated]\n");

        let md_out = render_items("select", "html5", items, false, OutputFormat::Md);
        assert_eq!(md_out, "- `/html/body/p`: abcd... [truncated]\n");

        let html_out = render_items("select", "html5", items, false, OutputFormat::Html);
        assert_eq!(
            html_out,
            "<ul><li><code>/html/body/p</code>: abcd... [truncated]</li></ul>\n"
        );
    }
}
