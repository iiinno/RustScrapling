//! Login-free Reddit mirror ladder (#320):
//! - `subreddit` (hot/new/top): `.rss` feed -> Redlib public instance rotation -> `site:reddit.com/r/<sub>`
//! - `search`: `search.rss` (respects 429, immediate demotion) -> Redlib search -> Arctic Shift (when subreddit is given) -> `site:reddit.com`
//! - `post` / `comments`: comments `.rss` (flat) -> Redlib post page (comment tree) -> Arctic Shift comments
//!
//! Cross-cutting guarantees:
//! - Concurrent Redlib health probe + on-disk TTL cache (overridable via CLI/env/file)
//! - Bot wall classification (Gandalf / Anubis / Cloudflare / Reddit block) distinct from 429, empty, and transport errors
//! - Short-TTL feed cache to avoid repeating identical fetches
//! - Untrusted content wrapping (`<<<RUSTSCRAPLING_UNTRUSTED_CONTENT ...>>>`) with marker collision escaping,
//!   control-character stripping, response size cap, and same-host HTTPS-only redirect restriction
//! - Transparent provenance in every output: `channel`, `fetch_path`, `elapsed_ms`, `freshness`, `attempts`

use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{json, Value};

use crate::sources_common::env_non_empty;
pub use crate::sources_common::{
    strip_control_chars, unix_secs_to_iso_utc, validate_redirect_target, wrap_untrusted,
};

mod channels;
mod fetchers;
mod http_and_health;
mod parsers;
mod render_and_cache;
#[cfg(test)]
mod tests;

use channels::{run_post, run_search, run_subreddit};
use http_and_health::resolve_redlib_instances;
use render_and_cache::{
    default_cache_dir, emit_output, has_env_proxy, normalize_subreddit, parse_post_target,
    typed_error,
};

pub(super) const DEFAULT_REDDIT_RSS_BASE: &str = "https://www.reddit.com";
pub(super) const DEFAULT_REDDIT_OLD_JSON_BASE: &str = "https://old.reddit.com";
pub(super) const DEFAULT_ARCTIC_SHIFT_BASE: &str = "https://arctic-shift.photon-reddit.com";
pub(super) const DEFAULT_DDG_HTML_URL: &str = "https://html.duckduckgo.com/html/";

/// Compliant descriptive User-Agent for `old.reddit.com/*.json` requests.
pub(super) const REDDIT_JSON_USER_AGENT: &str = concat!(
    "rustscrapling/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/iiinno/RustScrapling)"
);

/// Per-leg sub-budgets enforced under the single overall ladder deadline (`cfg.timeout`).
/// Kept strictly under 2s so 429/blocked/stalled legs fail fast and never stall tail latency.
pub(super) const PRIMARY_LEG_BUDGET: Duration = Duration::from_millis(1_800);
pub(super) const ARCTIC_SHIFT_LEG_BUDGET: Duration = Duration::from_millis(1_800);
pub(super) const REDLIB_LEG_BUDGET: Duration = Duration::from_millis(1_800);
/// Hedged racing delay before launching the secondary Reddit leg in parallel when
/// the primary leg has not yet responded.
pub(super) const PRIMARY_HEDGE_DELAY: Duration = Duration::from_millis(160);
/// Hedged racing delay between top-ranked Redlib mirrors.
pub(super) const REDLIB_HEDGE_DELAY: Duration = Duration::from_millis(120);

/// Built-in default public Redlib instances.
/// Source: https://github.com/redlib-org/redlib-instances (`instances.json`).
/// Overridable via `--redlib-instances`, `RUSTSCRAPLING_REDLIB_INSTANCES`,
/// or `RUSTSCRAPLING_REDLIB_INSTANCES_FILE`.
pub(super) const DEFAULT_REDLIB_INSTANCES: &[&str] = &[
    "https://redlib.catsarch.com",
    "https://redlib.perennialte.ch",
    "https://redlib.privacyredirect.com",
    "https://redlib.vimmer.dev",
    "https://redlib.r4fo.com",
    "https://rl.bloat.cat",
];

pub(super) const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0";

pub(super) const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub(super) const DEFAULT_MAX_REDIRECTS: usize = 3;
pub(super) const DEFAULT_CACHE_TTL_SECS: u64 = 180;
pub(super) const DEFAULT_PROBE_TTL_SECS: u64 = 300;
pub(super) const DEFAULT_PROBE_TIMEOUT_MS: u64 = 1_500;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum RedditOutputFormat {
    #[default]
    Json,
    Md,
    Text,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum SubredditSort {
    #[default]
    Hot,
    New,
    Top,
}

impl SubredditSort {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Hot => "hot",
            Self::New => "new",
            Self::Top => "top",
        }
    }
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum SearchSort {
    #[default]
    Relevance,
    Hot,
    Top,
    New,
    Comments,
}

impl SearchSort {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Hot => "hot",
            Self::Top => "top",
            Self::New => "new",
            Self::Comments => "comments",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum TimeFilter {
    Hour,
    Day,
    Week,
    Month,
    Year,
    All,
}

impl TimeFilter {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
            Self::All => "all",
        }
    }
}

#[derive(Args, Debug, Clone)]
pub struct RedditCommonArgs {
    /// Output format (default: json).
    #[arg(long, value_enum, global = true)]
    pub format: Option<RedditOutputFormat>,
    /// Shorthand for `--format md`.
    #[arg(long, global = true)]
    pub md: bool,
    /// Save full output to a file and print a compact JSON receipt to stdout.
    #[arg(long, global = true)]
    pub out: Option<PathBuf>,
    /// Per-request HTTP timeout in seconds.
    #[arg(long, default_value_t = 12, global = true)]
    pub timeout: u64,
    /// Bypass environment HTTP proxies.
    #[arg(long, global = true)]
    pub direct: bool,
    /// Bypass both the short-TTL feed cache and the Redlib health cache.
    #[arg(long, global = true)]
    pub no_cache: bool,
    /// Short-TTL feed cache duration in seconds.
    #[arg(long, default_value_t = DEFAULT_CACHE_TTL_SECS, global = true)]
    pub cache_ttl: u64,
    /// Directory for feed and Redlib health cache files (or set RUSTSCRAPLING_REDDIT_CACHE_DIR).
    #[arg(long, global = true)]
    pub cache_dir: Option<PathBuf>,
    /// Comma-separated Redlib instance base URLs (or set RUSTSCRAPLING_REDLIB_INSTANCES / RUSTSCRAPLING_REDLIB_INSTANCES_FILE).
    #[arg(long, global = true)]
    pub redlib_instances: Option<String>,
    /// Optional RustXNG / SearXNG JSON search endpoint for `site:reddit.com` fallback (or set RUSTXNG_ENDPOINT / RUSTSCRAPLING_SEARCH_PROVIDER_URL).
    #[arg(long, global = true)]
    pub provider_url: Option<String>,
    /// Maximum response body size in bytes.
    #[arg(long, default_value_t = DEFAULT_MAX_BODY_BYTES, global = true)]
    pub max_body_bytes: usize,
    /// Maximum same-host HTTPS redirects to follow.
    #[arg(long, default_value_t = DEFAULT_MAX_REDIRECTS, global = true)]
    pub max_redirects: usize,
}

#[derive(Args, Debug, Clone)]
pub struct RedditArgs {
    #[command(subcommand)]
    pub action: RedditAction,
    #[command(flatten)]
    pub common: RedditCommonArgs,
}

#[derive(Subcommand, Debug, Clone)]
pub enum RedditAction {
    /// Fetch hot, new, or top posts from a subreddit (RSS -> Redlib rotation -> site:reddit.com).
    #[command(alias = "sub", alias = "r")]
    Subreddit {
        /// Subreddit name (e.g. "rust" or "r/rust").
        subreddit: String,
        /// Listing sort order.
        #[arg(long, value_enum, default_value_t = SubredditSort::Hot)]
        sort: SubredditSort,
        /// Optional time window (used with `--sort top`).
        #[arg(long, value_enum)]
        time: Option<TimeFilter>,
        /// Maximum number of posts to return.
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// Search Reddit without login (search.rss -> Redlib -> Arctic Shift -> site:reddit.com).
    Search {
        /// Search query string.
        query: String,
        /// Optional subreddit scope (enables Arctic Shift channel and scopes search).
        #[arg(short = 'r', long)]
        subreddit: Option<String>,
        /// Search sort order.
        #[arg(long, value_enum, default_value_t = SearchSort::Relevance)]
        sort: SearchSort,
        /// Optional time window filter.
        #[arg(long, value_enum)]
        time: Option<TimeFilter>,
        /// Maximum number of posts to return.
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// Fetch a Reddit post and its comments (comments .rss -> Redlib tree -> Arctic Shift).
    #[command(alias = "comments", alias = "thread")]
    Post {
        /// Post URL (reddit.com / old.reddit.com / redlib), `/r/<sub>/comments/<id>`, or bare post ID.
        target: String,
        /// Optional subreddit name when passing a bare post ID.
        #[arg(short = 'r', long)]
        subreddit: Option<String>,
        /// Maximum number of comments to return.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailureKind {
    BotWall(String),
    RateLimited,
    Empty,
    HttpStatus(u16),
    RedirectBlocked,
    ResponseTooLarge,
    Transport,
    ParseError,
    Skipped,
}

impl FailureKind {
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Self::BotWall(_) => "bot_wall",
            Self::RateLimited => "rate_limited",
            Self::Empty => "empty",
            Self::HttpStatus(_) => "http_status",
            Self::RedirectBlocked => "redirect_blocked",
            Self::ResponseTooLarge => "response_too_large",
            Self::Transport => "transport",
            Self::ParseError => "parse_error",
            Self::Skipped => "skipped",
        }
    }

    pub(super) fn bot_wall_provider(&self) -> Option<&str> {
        match self {
            Self::BotWall(p) => Some(p.as_str()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ChannelFailure {
    pub(super) kind: FailureKind,
    pub(super) status: Option<u16>,
    pub(super) detail: String,
}

impl ChannelFailure {
    pub(super) fn new(kind: FailureKind, status: Option<u16>, detail: impl Into<String>) -> Self {
        Self {
            kind,
            status,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ChannelAttempt {
    pub(super) channel: String,
    pub(super) instance: Option<String>,
    pub(super) outcome: String,
    pub(super) failure_kind: Option<FailureKind>,
    pub(super) status: Option<u16>,
    pub(super) elapsed_ms: u64,
    pub(super) detail: Option<String>,
}

impl ChannelAttempt {
    pub(super) fn ok(
        channel: &str,
        instance: Option<String>,
        status: Option<u16>,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            channel: channel.to_owned(),
            instance,
            outcome: "ok".to_owned(),
            failure_kind: None,
            status,
            elapsed_ms,
            detail: None,
        }
    }

    pub(super) fn failed(
        channel: &str,
        instance: Option<String>,
        failure: &ChannelFailure,
        elapsed_ms: u64,
    ) -> Self {
        let outcome = if matches!(failure.kind, FailureKind::Skipped) {
            "skipped"
        } else {
            "failed"
        };
        Self {
            channel: channel.to_owned(),
            instance,
            outcome: outcome.to_owned(),
            failure_kind: Some(failure.kind.clone()),
            status: failure.status,
            elapsed_ms,
            detail: Some(failure.detail.clone()),
        }
    }

    pub(super) fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("channel".into(), json!(self.channel));
        if let Some(inst) = &self.instance {
            obj.insert("instance".into(), json!(inst));
        }
        obj.insert("outcome".into(), json!(self.outcome));
        if let Some(kind) = &self.failure_kind {
            obj.insert("failure_kind".into(), json!(kind.as_str()));
            if let Some(provider) = kind.bot_wall_provider() {
                obj.insert("bot_wall_provider".into(), json!(provider));
            }
        }
        if let Some(st) = self.status {
            obj.insert("status".into(), json!(st));
        }
        obj.insert("elapsed_ms".into(), json!(self.elapsed_ms));
        if let Some(detail) = &self.detail {
            obj.insert("detail".into(), json!(detail));
        }
        Value::Object(obj)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct RawPost {
    pub(super) id: Option<String>,
    pub(super) title: String,
    pub(super) author: Option<String>,
    pub(super) subreddit: Option<String>,
    pub(super) url: String,
    pub(super) permalink: Option<String>,
    pub(super) score: Option<i64>,
    pub(super) num_comments: Option<u64>,
    pub(super) created_utc: Option<String>,
    pub(super) body: String,
    pub(super) flair: Option<String>,
    pub(super) upvote_ratio: Option<f64>,
    pub(super) awards: Option<u64>,
    pub(super) is_nsfw: Option<bool>,
    pub(super) is_spoiler: Option<bool>,
    pub(super) is_stickied: Option<bool>,
    pub(super) domain: Option<String>,
    pub(super) media_url: Option<String>,
    pub(super) crosspost_parent: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct RawComment {
    pub(super) id: Option<String>,
    pub(super) parent_id: Option<String>,
    pub(super) author: Option<String>,
    pub(super) score: Option<i64>,
    pub(super) created_utc: Option<String>,
    pub(super) depth: usize,
    pub(super) body: String,
    pub(super) author_flair: Option<String>,
    pub(super) awards: Option<u64>,
    pub(super) is_submitter: Option<bool>,
    pub(super) distinguished: Option<String>,
    pub(super) stickied: Option<bool>,
    pub(super) controversiality: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct PostTarget {
    pub subreddit: Option<String>,
    pub post_id: String,
}

#[derive(Clone, Debug)]
pub(super) struct ResolvedConfig {
    pub(super) format: RedditOutputFormat,
    pub(super) out: Option<PathBuf>,
    pub(super) timeout: Duration,
    pub(super) direct: bool,
    pub(super) no_cache: bool,
    pub(super) cache_ttl: u64,
    pub(super) cache_dir: PathBuf,
    pub(super) rss_base: String,
    pub(super) old_json_base: String,
    pub(super) arctic_shift_base: String,
    pub(super) redlib_instances: Vec<String>,
    pub(super) provider_url: Option<String>,
    pub(super) site_search_html_url: String,
    pub(super) site_search_html_url_override: Option<String>,
    pub(super) max_body_bytes: usize,
    pub(super) max_redirects: usize,
    pub(super) probe_ttl_secs: u64,
    pub(super) probe_timeout: Duration,
}

impl ResolvedConfig {
    pub(super) fn fetch_path_label(&self) -> &'static str {
        if self.direct || !has_env_proxy() {
            "http_direct"
        } else {
            "http_proxy"
        }
    }

    pub(super) fn from_common(common: &RedditCommonArgs) -> Result<Self, String> {
        if common.md && common.format.is_some() {
            return Err(typed_error(
                "invalid_arguments",
                "--md cannot be combined with --format",
                "Pass either --md or --format <json|md|text>",
                None,
            ));
        }
        let format = if common.md {
            RedditOutputFormat::Md
        } else {
            common.format.unwrap_or(RedditOutputFormat::Json)
        };
        if common.timeout == 0 {
            return Err(typed_error(
                "invalid_arguments",
                "--timeout must be at least 1 second",
                "Pass --timeout 12 (or another positive integer)",
                None,
            ));
        }
        if common.max_body_bytes == 0 {
            return Err(typed_error(
                "invalid_arguments",
                "--max-body-bytes must be greater than 0",
                "Use default 2097152 or a positive byte cap",
                None,
            ));
        }

        let cache_dir = common
            .cache_dir
            .clone()
            .or_else(|| {
                std::env::var("RUSTSCRAPLING_REDDIT_CACHE_DIR")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(default_cache_dir);

        let rss_base = env_non_empty("RUSTSCRAPLING_REDDIT_RSS_BASE")
            .unwrap_or_else(|| DEFAULT_REDDIT_RSS_BASE.to_owned())
            .trim_end_matches('/')
            .to_owned();

        let old_json_base = env_non_empty("RUSTSCRAPLING_REDDIT_JSON_BASE")
            .or_else(|| env_non_empty("RUSTSCRAPLING_REDDIT_OLD_JSON_BASE"))
            .unwrap_or_else(|| DEFAULT_REDDIT_OLD_JSON_BASE.to_owned())
            .trim_end_matches('/')
            .to_owned();

        let arctic_shift_base = env_non_empty("RUSTSCRAPLING_ARCTIC_SHIFT_BASE")
            .unwrap_or_else(|| DEFAULT_ARCTIC_SHIFT_BASE.to_owned())
            .trim_end_matches('/')
            .to_owned();

        let redlib_instances = resolve_redlib_instances(common.redlib_instances.as_deref())?;

        let provider_url = common
            .provider_url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| env_non_empty("RUSTSCRAPLING_SEARCH_PROVIDER_URL"))
            .or_else(|| env_non_empty("RUSTXNG_ENDPOINT"));

        let site_search_html_url_override = env_non_empty("RUSTSCRAPLING_REDDIT_SITE_SEARCH_URL");
        let site_search_html_url = site_search_html_url_override
            .clone()
            .or_else(|| env_non_empty("RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL"))
            .unwrap_or_else(|| DEFAULT_DDG_HTML_URL.to_owned());

        let probe_ttl_secs = env_non_empty("RUSTSCRAPLING_REDDIT_PROBE_TTL_SECS")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_PROBE_TTL_SECS);

        let probe_timeout_ms = env_non_empty("RUSTSCRAPLING_REDDIT_PROBE_TIMEOUT_MS")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .unwrap_or(DEFAULT_PROBE_TIMEOUT_MS);

        Ok(Self {
            format,
            out: common.out.clone(),
            timeout: Duration::from_secs(common.timeout),
            direct: common.direct,
            no_cache: common.no_cache,
            cache_ttl: common.cache_ttl,
            cache_dir,
            rss_base,
            old_json_base,
            arctic_shift_base,
            redlib_instances,
            provider_url,
            site_search_html_url,
            site_search_html_url_override,
            max_body_bytes: common.max_body_bytes,
            max_redirects: common.max_redirects,
            probe_ttl_secs,
            probe_timeout: Duration::from_millis(probe_timeout_ms),
        })
    }

    pub(super) fn backend_fingerprint(&self) -> String {
        format!(
            "rss={}|json={}|redlib={}|arctic={}|prov={}|html={}",
            self.rss_base,
            self.old_json_base,
            self.redlib_instances.join(","),
            self.arctic_shift_base,
            self.provider_url.as_deref().unwrap_or(""),
            self.site_search_html_url,
        )
    }
}

pub fn run(args: RedditArgs) -> Result<(), String> {
    let cfg = ResolvedConfig::from_common(&args.common)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| {
            typed_error(
                "runtime",
                &format!("Tokio runtime initialization failed: {e}"),
                "Retry the command",
                None,
            )
        })?;
    rt.block_on(run_async(args.action, cfg))
}

pub(super) async fn run_async(action: RedditAction, cfg: ResolvedConfig) -> Result<(), String> {
    let started = Instant::now();
    let payload = match action {
        RedditAction::Subreddit {
            subreddit,
            sort,
            time,
            limit,
        } => {
            let sub = normalize_subreddit(&subreddit)?;
            let limit = limit.clamp(1, 100);
            run_subreddit(&cfg, &sub, sort, time, limit, started).await?
        }
        RedditAction::Search {
            query,
            subreddit,
            sort,
            time,
            limit,
        } => {
            let trimmed = query.trim();
            if trimmed.is_empty() {
                return Err(typed_error(
                    "invalid_arguments",
                    "search query cannot be empty",
                    "Pass a non-empty search query string",
                    None,
                ));
            }
            let sub = match subreddit {
                Some(raw) => Some(normalize_subreddit(&raw)?),
                None => None,
            };
            let limit = limit.clamp(1, 100);
            run_search(&cfg, trimmed, sub.as_deref(), sort, time, limit, started).await?
        }
        RedditAction::Post {
            target,
            subreddit,
            limit,
        } => {
            let parsed = parse_post_target(&target, subreddit.as_deref())?;
            let limit = limit.clamp(1, 200);
            run_post(&cfg, &parsed, limit, started).await?
        }
    };

    emit_output(&payload, cfg.format, cfg.out.as_deref())
}
