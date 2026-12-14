//! Top-level CLI argument definitions (`Cli`, `Command`, output options, and action enums).

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::select_cmd::{DEFAULT_SELECT_HTML_MAX_CHARS, DEFAULT_SELECT_TEXT_MAX_CHARS};

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum OutputFormat {
    Json,
    Ndjson,
    Text,
    Md,
    Html,
}

#[derive(Args)]
pub(crate) struct OutputOptions {
    /// Output format; JSON is the default for agents.
    #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
    pub(crate) format: OutputFormat,
    /// Save full results to a file; print a small JSON receipt to stdout.
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Maximum number of characters printed to stdout (excluding file output).
    #[arg(long)]
    pub(crate) max_chars: Option<usize>,
}

/// Upstream `scrapling mcp` options.
#[derive(Args)]
pub(crate) struct McpArgs {
    /// Serve the streamable-http transport instead of stdio.
    #[arg(long)]
    pub(crate) http: bool,
    /// Host to bind with --http ('0.0.0.0' accepts network connections).
    #[arg(long, default_value = "127.0.0.1")]
    pub(crate) host: String,
    /// Port to bind with --http.
    #[arg(long, default_value_t = 8000)]
    pub(crate) port: u16,
    /// Chromium-compatible browser for the browser tools.
    #[arg(long)]
    pub(crate) executable_path: Option<String>,
    /// Require `Authorization: Bearer <token>` (--http only). SCRAPLING_MCP_AUTH_TOKEN
    /// keeps it out of the process list.
    #[arg(long)]
    pub(crate) auth_token: Option<String>,
    /// Enable DNS-rebinding protection for this host, e.g. 'mcp.example.com:8000' (repeatable).
    #[arg(long = "allowed-host")]
    pub(crate) allowed_host: Vec<String>,
    /// Serve --http without authentication (not recommended).
    #[arg(long)]
    pub(crate) no_auth: bool,
    /// On a non-loopback --host, also let tools fetch loopback/private
    /// addresses (refused by default to prevent SSRF into the local network).
    #[arg(long)]
    pub(crate) allow_private_network: bool,
    /// Internal host name or address that tools may fetch on a non-loopback
    /// --host (repeatable).
    #[arg(long = "allow-internal-host")]
    pub(crate) allow_internal_host: Vec<String>,
    /// Launch Chrome with `--no-sandbox` (unsafe; only for root or containers without a usable sandbox).
    #[arg(long)]
    pub(crate) chrome_no_sandbox: bool,
    #[command(flatten)]
    pub(crate) limitbreak: crate::limitbreak::LimitBreakArgs,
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
  research  brain  verify  map  dossier  ledger  mission  crawl  replay  x  reddit  social  official

Auth, Daemon & Sessions:
  auth  daemon  session  network  learning

AI & Integration:
  mcp  skills  shell  plugin  vault  adapter  app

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
pub(crate) struct Cli {
    /// Fail fast instead of waiting for interactive input or browser sign-in.
    #[arg(long, global = true)]
    pub(crate) no_input: bool,
    /// Disable automatic update checks for this invocation.
    #[arg(long, global = true)]
    pub(crate) no_auto_update: bool,
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Start, stop, or inspect the local daemon (reuses warm sessions and learned tiers).
    Daemon(crate::daemon::DaemonArgs),
    /// Open, reuse, or persist named browser/HTTP sessions hosted by the daemon.
    Session(crate::sessions::SessionArgs),
    /// Run the Scrapling-compatible MCP server (16 tools) over stdio or streamable HTTP.
    Mcp(McpArgs),
    /// Fetch a page and write HTML, Markdown, or text directly to a file.
    Extract(crate::extract::ExtractArgs),
    /// Install Obscura (default browser), Chrome for Testing (WAF tier), or both with SHA-256 verification.
    Install(crate::install::InstallArgs),
    /// Check installed browsers, shared libraries, and Chrome sandbox health (or run --bench).
    Doctor(crate::doctor_bench::DoctorArgs),
    /// Inspect built-in personas and run cross-layer consistency self-checks.
    Persona(crate::persona_cmd::PersonaArgs),
    /// Open the interactive scraping console.
    Shell(crate::shell::ShellArgs),
    /// Search recent upstream requests recorded by the daemon.
    Network(crate::sessions::NetworkArgs),
    /// Fetch a page via plain HTTP only and extract clean article content (no browser).
    Get {
        /// Target URL(s). Optional when --stdin is set; multiple URLs stream NDJSON.
        #[arg(id = "url", value_name = "URL", required_unless_present = "stdin")]
        urls: Vec<String>,
        #[command(flatten)]
        batch: crate::batch_explain::BatchArgs,
        #[command(flatten)]
        explain: crate::batch_explain::ExplainArgs,
        #[command(flatten)]
        options: crate::network::RequestOptions,
    },
    /// Automatically choose HTTP or a configured CDP browser tier.
    Auto {
        /// Target URL(s). Optional when --stdin is set; multiple URLs stream NDJSON.
        #[arg(id = "url", value_name = "URL", required_unless_present = "stdin")]
        urls: Vec<String>,
        #[command(flatten)]
        batch: crate::batch_explain::BatchArgs,
        #[command(flatten)]
        explain: crate::batch_explain::ExplainArgs,
        #[command(flatten)]
        options: crate::network::RequestOptions,
    },
    /// Render a URL in the configured browser.
    Fetch {
        url: String,
        #[command(flatten)]
        explain: crate::batch_explain::ExplainArgs,
        #[command(flatten)]
        options: crate::network::RequestOptions,
    },
    /// Fetch using the browser's stealth path (no unconditional Runtime.enable).
    Stealth {
        url: String,
        #[command(flatten)]
        explain: crate::batch_explain::ExplainArgs,
        #[command(flatten)]
        options: crate::network::RequestOptions,
    },
    /// HTTP POST with an optional --data body.
    Post {
        url: String,
        #[command(flatten)]
        options: crate::network::RequestOptions,
    },
    /// HTTP PUT with an optional --data body.
    Put {
        url: String,
        #[command(flatten)]
        options: crate::network::RequestOptions,
    },
    /// HTTP DELETE.
    Delete {
        url: String,
        #[command(flatten)]
        options: crate::network::RequestOptions,
    },
    /// Convert a local HTML file or HTTP URL to a safe article representation.
    Md {
        target: String,
        #[command(flatten)]
        options: crate::network::RequestOptions,
    },
    /// Follow links according to a bounded TOML crawler specification.
    Crawl(crate::crawler::CrawlArgs),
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
    Research(crate::research::ResearchArgs),
    /// Opt-in Local Research Brain: fast offline BM25 search, stats, indexing, and TTL/LRU cache management.
    Brain(crate::brain::BrainArgs),
    /// Fact-check a claim by collecting supporting, refuting, and primary/newer sources in parallel.
    Verify(crate::verify::VerifyArgs),
    /// Map a site's URLs quickly via llms.txt, sitemaps, feeds, and top-page links (no TOML needed).
    Map(crate::map::MapArgs),
    /// Fetch dozens of URLs concurrently, cluster duplicates, and compress into one cited dossier.
    Dossier(crate::dossier::DossierArgs),
    /// Semantic Web-Git tracker: watch pages, self-heal selectors, diff semantics, and verify SHA-256 provenance.
    Ledger {
        #[command(subcommand)]
        action: crate::ledger::LedgerAction,
    },
    /// Persistent evidence graph & hypothesis-splitting research mission (imozuru + grove-insight).
    Mission(crate::mission::MissionArgs),
    /// Fetch X (Twitter) posts, comments, profiles, and searches without login via mirror ladders.
    X(crate::sources_x::XArgs),
    /// Fetch Reddit subreddits, search results, and post comments via a login-free mirror ladder.
    Reddit(crate::sources_reddit::RedditArgs),
    /// Fetch Bluesky, Mastodon, Telegram, Hatena Bookmark, Zenn, note, Qiita, and Substack without login.
    Social(crate::sources_social::SocialArgs),
    /// Extract transcripts, chapters, and links from YouTube, Podcast RSS, or subtitle URLs over pure HTTP.
    Media(crate::sources_media::MediaArgs),
    /// Discover, magic-byte verify, and content-hash download images from a webpage or direct image URL.
    Images(crate::media_download::ImagesArgs),
    /// Fetch official primary sources (SEC EDGAR, Japan e-Gov laws, World Bank, EDINET, e-Stat) as structured JSON/Markdown/CSV.
    Official(crate::sources_official::OfficialArgs),
    /// Deterministically re-extract content from a saved WARC/1.1 (.warc / .warc.gz) archive.
    Replay {
        /// Path to the WARC/1.1 archive file (.warc or .warc.gz).
        warc: std::path::PathBuf,
        /// Optional research query for BM25 paragraph ranking.
        #[arg(long)]
        query: Option<String>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = crate::research::ResearchFormat::Md)]
        format: crate::research::ResearchFormat,
    },
    /// Inspect, export, or import per-domain tier learning statistics (no URLs or bodies).
    Learning {
        #[command(subcommand)]
        action: LearningAction,
    },
    /// Manage dedicated login browser profiles and explicit per-domain grants.
    Auth {
        #[command(subcommand)]
        action: crate::auth::AuthAction,
    },
    /// Manage Read-Only Auth Vault profiles, encrypted local credentials, and audit logs.
    Vault {
        #[command(subcommand)]
        action: crate::vault::VaultAction,
    },
    /// Auto-API Distiller: capture backing JSON APIs from SPAs and manage Ladder Rung 0 playbooks.
    Distill(crate::distill::DistillArgs),
    /// Compile HAR 1.2 traffic into reusable site API adapters with secret isolation and drift fallback.
    Adapter(crate::adapter::AdapterArgs),
    /// Learn and run opt-in mobile app client API adapters with vault secret isolation and health fallback.
    App(crate::app_client::AppArgs),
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
pub(crate) enum PluginAction {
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
pub(crate) enum SkillsAction {
    /// List all binary-bundled skills with sizes, versions, and SHA-256 hashes.
    List {
        /// Emit machine-readable JSON metadata.
        #[arg(long)]
        json: bool,
    },
    /// Print a version-matched bundled SKILL.md (defaults to `core`).
    #[command(alias = "print")]
    Get {
        /// Optional bundled skill name (`core`, `research`, `memory`, `sources`).
        name: Option<String>,
        /// Emit a minimal low-token version suited for agent system prompts.
        #[arg(long)]
        compact: bool,
    },
    /// Export bundled SKILL.md files to a local directory without overwriting modified files.
    Install {
        /// Target directory (defaults to ~/.config/rscr/skills).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Install only a single named skill instead of all bundled skills.
        #[arg(long)]
        name: Option<String>,
        /// Overwrite locally modified skill files.
        #[arg(long)]
        force: bool,
        /// Emit machine-readable JSON status per skill.
        #[arg(long)]
        json: bool,
    },
    /// Compare installed local skill files against the binary-bundled versions.
    Diff {
        /// Target directory (defaults to ~/.config/rscr/skills).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Diff only a single named skill instead of all bundled skills.
        #[arg(long)]
        name: Option<String>,
        /// Emit machine-readable JSON diff summary.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum LearningAction {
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
