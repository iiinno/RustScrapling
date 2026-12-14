//! Login-free X (Twitter) mirror ladder adapter (Issue #319).
//!
//! Chains public third-party channels without requiring user accounts or cookies:
//! - `read`: FxEmbed v2 status -> FxEmbed v1 status -> Syndication (`cdn.syndication.twimg.com/tweet-result`)
//! - `comments`: FxEmbed v2 conversation (`GET /2/conversation/<id>?count=N`, cursor pagination)
//! - `profile`: FxEmbed v2 profile statuses (`with_replies=1`, 1 retry) -> Nitter `/<handle>`
//! - `search`: Nitter public instance rotation (parallel health probe + 30-min cache +
//!   immediate demotion + query decomposition & local re-ranking) || local `site:x.com`
//!   search -> FxEmbed v2 search
//!
//! Cross-cutting guarantees:
//! - Explicit bot-wall classification (Anubis / Cloudflare markers distinguished from
//!   0-result `Empty`, `429 RateLimited`, `403 Forbidden`, and `Transport` failures).
//! - Untrusted content wrapping (`<<<RUSTSCRAPLING_UNTRUSTED_CONTENT ...>>>`) with
//!   case-insensitive marker collision escaping, control/bidi-character stripping,
//!   response body byte caps, and same-host HTTPS redirect enforcement.
//! - Every result reports the actual `channel`, `elapsed_ms`, and `freshness`
//!   (newest post timestamp), plus per-channel `attempts` diagnostics.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{json, Map, Value};

use crate::policy;
use crate::sources_common::{
    env_non_empty, typed_error, typed_ladder_error as common_typed_ladder_error, validate_base_url,
};
pub use crate::sources_common::{
    escape_untrusted_markers, sanitize_and_wrap_untrusted, strip_control_chars,
};

pub(crate) mod commands;
pub mod doctor;
mod http_and_nitter;
mod parsers;
mod render;
#[cfg(test)]
mod tests;
pub(crate) mod yahoo_realtime;

use commands::{run_comments, run_profile, run_read, run_search};
use render::emit_output;

pub(super) const DEFAULT_FXEMBED_BASE: &str = "https://api.fxtwitter.com";
pub(super) const DEFAULT_SYNDICATION_URL: &str = "https://cdn.syndication.twimg.com/tweet-result";
pub(super) const DEFAULT_VXTWITTER_BASE: &str = "https://api.vxtwitter.com";
pub(super) const DEFAULT_X_HEDGE_DELAY_MS: u64 = 180;
pub(super) const DEFAULT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024; // 4 MiB
pub(super) const MAX_REDIRECTS: usize = 5;
pub(super) const NITTER_CACHE_TTL_SECS: u64 = 30 * 60; // 30 minutes
pub(super) const NITTER_DEMOTION_TTL_SECS: u64 = 30 * 60; // 30 minutes
pub(super) const NITTER_PROBE_MAX_TIMEOUT_SECS: u64 = 4;

/// Browser User-Agent required by FxEmbed v2 (bare HTTP/Python UAs receive 403).
pub const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

/// Default public Nitter instance table (10 instances; overridable via CLI/env/file).
pub const DEFAULT_NITTER_INSTANCES: &[&str] = &[
    "https://nitter.mie.foundation",
    "https://nitter.privacyredirect.com",
    "https://nitter.catsarch.com",
    "https://xcancel.com",
    "https://nitter.net",
    "https://nitter.tiekoetter.com",
    "https://nitter.space",
    "https://nitter.uni-sonia.com",
    "https://nitter.perennialte.ch",
    "https://lightbrd.com",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum XOutputFormat {
    Json,
    Md,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Default)]
pub enum XSearchSort {
    #[default]
    Relevance,
    Recent,
    Likes,
    Views,
}

#[derive(Clone, Debug, Args)]
pub struct XCommonArgs {
    /// Output format (JSON is the default for agents).
    #[arg(long, value_enum, global = true)]
    pub format: Option<XOutputFormat>,
    /// Shorthand for `--format md`.
    #[arg(long, global = true)]
    pub md: bool,
    /// Save full output to a file and print a compact JSON receipt to stdout.
    #[arg(long, global = true, value_name = "PATH")]
    pub out: Option<PathBuf>,
    /// Maximum characters printed to stdout (excluding file output).
    #[arg(long, global = true)]
    pub max_chars: Option<usize>,
    /// Per-request HTTP timeout in seconds.
    #[arg(long, global = true, default_value_t = 15)]
    pub timeout: u64,
    /// Direct HTTP without environment proxies.
    #[arg(long, global = true)]
    pub direct: bool,
    /// Override FxEmbed API base URL (env: RUSTSCRAPLING_X_FXEMBED_URL).
    #[arg(long, global = true, value_name = "URL")]
    pub fx_base_url: Option<String>,
    /// Override Syndication endpoint URL (env: RUSTSCRAPLING_X_SYNDICATION_URL).
    #[arg(long, global = true, value_name = "URL")]
    pub syndication_url: Option<String>,
    /// Override Yahoo! Realtime Search base URL (env: RUSTSCRAPLING_YAHOO_REALTIME_BASE_URL).
    #[arg(long, global = true, value_name = "URL")]
    pub yahoo_realtime_url: Option<String>,
    /// Comma-separated Nitter instance base URLs overriding the built-in table
    /// (env: RUSTSCRAPLING_X_NITTER_INSTANCES).
    #[arg(long, global = true, value_name = "URLS")]
    pub nitter_instances: Option<String>,
    /// Path to JSON array or newline-separated Nitter instance list
    /// (env: RUSTSCRAPLING_X_NITTER_INSTANCES_FILE).
    #[arg(long, global = true, value_name = "PATH")]
    pub nitter_instances_file: Option<PathBuf>,
    /// Path to Nitter health probe cache JSON file (env: RUSTSCRAPLING_X_NITTER_CACHE_PATH).
    #[arg(long, global = true, value_name = "PATH")]
    pub cache_path: Option<PathBuf>,
    /// Disable untrusted-content boundary markers (control characters are still stripped).
    #[arg(long, global = true)]
    pub no_wrap_untrusted: bool,
    /// Allow returning exit 0 when 0 items are returned.
    #[arg(long, global = true)]
    pub allow_empty: bool,
}

#[derive(Clone, Debug, Args)]
pub struct XArgs {
    #[command(flatten)]
    pub common: XCommonArgs,
    #[command(subcommand)]
    pub action: XAction,
}

#[derive(Clone, Debug, Subcommand)]
pub enum XAction {
    /// Read a single X post via FxEmbed v2 -> FxEmbed v1 -> Syndication.
    Read {
        /// X status URL or numeric tweet ID.
        target: String,
        /// Follow `in_reply_to_id` upward to reconstruct the chronological parent thread.
        #[arg(long)]
        unroll: bool,
        /// Maximum number of posts in an unrolled thread (including the target post).
        #[arg(long, default_value_t = 10)]
        max_thread: usize,
    },
    /// Fetch conversation thread and replies via FxEmbed v2 conversation (cursor paginated).
    #[command(alias = "replies", alias = "thread")]
    Comments {
        /// X status URL or numeric tweet ID.
        target: String,
        /// Maximum number of replies to collect.
        #[arg(long, default_value_t = 20)]
        count: usize,
        /// Starting pagination cursor, if resuming.
        #[arg(long)]
        cursor: Option<String>,
        /// Maximum number of conversation pages to fetch.
        #[arg(long, default_value_t = 3)]
        max_pages: usize,
    },
    /// Fetch a user's profile metadata and recent timeline via FxEmbed -> Nitter -> hydrated local search.
    #[command(alias = "user", alias = "timeline")]
    Profile {
        /// X handle (`@user`, `user`, or `https://x.com/user`).
        handle: String,
        /// Maximum number of posts to return.
        #[arg(long, default_value_t = 20)]
        count: usize,
        /// Exclude replies (`with_replies=0`; default sends `with_replies=1`).
        #[arg(long)]
        no_replies: bool,
        /// Local search (RustXNG / SearXNG) endpoint for hydrated profile fallback
        /// (falls back to RUSTXNG_ENDPOINT or RUSTSCRAPLING_SEARCH_PROVIDER_URL).
        #[arg(long, value_name = "URL")]
        provider_url: Option<String>,
        /// Disable the hydrated local search fallback.
        #[arg(long)]
        no_local_search: bool,
    },
    /// Search X posts via Nitter rotation || local site:x.com search (+ parallel hydration) -> FxEmbed v2 search.
    Search {
        /// Search query (keywords and optional operators).
        query: String,
        /// Maximum number of posts to return.
        #[arg(long, alias = "count", default_value_t = 20)]
        limit: usize,
        /// Local search (RustXNG / SearXNG) endpoint for parallel `site:x.com` leg
        /// (falls back to RUSTXNG_ENDPOINT or RUSTSCRAPLING_SEARCH_PROVIDER_URL).
        #[arg(long, value_name = "URL")]
        provider_url: Option<String>,
        /// Disable the parallel local `site:x.com` search leg.
        #[arg(long)]
        no_local_search: bool,
        /// Disable query decomposition when the full query returns 0 Nitter results.
        #[arg(long)]
        no_decompose: bool,
        /// Skip parallel FxEmbed/Syndication status hydration for discovered posts.
        #[arg(long)]
        no_hydrate: bool,
        /// Exclude bare profile/hashtag links, keeping only status posts (`kind == "post"`).
        #[arg(long)]
        posts_only: bool,
        /// Sort order for search results.
        #[arg(long, value_enum, default_value_t = XSearchSort::Relevance)]
        sort: XSearchSort,
        /// Keep only posts with at least N likes.
        #[arg(long)]
        min_likes: Option<u64>,
        /// Keep only posts created on or after this date (`YYYY-MM-DD`).
        #[arg(long, value_name = "YYYY-MM-DD")]
        since: Option<String>,
        /// Keep only posts created on or before this date (`YYYY-MM-DD`).
        #[arg(long, value_name = "YYYY-MM-DD")]
        until: Option<String>,
        /// Filter posts to a specific author handle (`@handle` or `handle`).
        #[arg(long, value_name = "HANDLE")]
        from: Option<String>,
        /// Filter posts by BCP-47 language code (e.g. `ja`, `en`).
        #[arg(long, value_name = "CODE")]
        lang: Option<String>,
        /// Exclude posts containing these case-insensitive keywords (repeatable or comma-separated).
        #[arg(long, value_name = "WORD", value_delimiter = ',')]
        exclude: Vec<String>,
        /// Filter posts by media type (e.g. `image` sends `mtype=image` to Yahoo! Realtime Search).
        #[arg(long, value_name = "TYPE")]
        media: Option<String>,
        /// Broad high-volume discovery: fan out multiple parallel RustXNG query legs to gather 20-50+ unique posts.
        #[arg(long)]
        broad: bool,
    },
    /// Fetch current X trending topics via Yahoo! Realtime buzzTrend (for Japanese) or FxEmbed v2 trends API.
    #[command(alias = "trending")]
    Trends {
        /// Maximum number of trending topics to return.
        #[arg(long, alias = "count", default_value_t = 20)]
        limit: usize,
        /// Filter trends by BCP-47 language code (e.g. `ja` routes to Yahoo! Realtime Search buzzTrend).
        #[arg(long, value_name = "CODE")]
        lang: Option<String>,
        /// Region/country code (e.g. `jp` or `japan` routes to Yahoo! Realtime Search buzzTrend).
        #[arg(long, value_name = "REGION")]
        region: Option<String>,
    },
    /// Inspect configured X backends (Yahoo! Realtime, FxEmbed, Syndication, Nitter) and optionally probe live reachability.
    Doctor {
        /// Run live HTTP reachability probes against all configured X backends and Nitter instances.
        #[arg(long)]
        probe: bool,
    },
}

#[derive(Clone, Debug)]
pub(super) struct XConfig {
    pub(super) fx_base_url: String,
    pub(super) syndication_url: String,
    pub(super) vx_base_url: Option<String>,
    pub(super) yahoo_realtime_base_url: String,
    pub(super) hedge_delay_ms: u64,
    pub(super) nitter_instances: Vec<String>,
    pub(super) nitter_explicit: bool,
    pub(super) cache_path: PathBuf,
    pub(super) timeout: Duration,
    pub(super) direct: bool,
    pub(super) max_body_bytes: usize,
    pub(super) wrap_untrusted: bool,
    pub(super) format: XOutputFormat,
    pub(super) out: Option<PathBuf>,
    pub(super) max_chars: Option<usize>,
    pub(super) allow_empty: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelFailureKind {
    BotWall,
    RateLimited,
    Forbidden,
    NotFound,
    UpstreamError,
    RedirectBlocked,
    SchemaDrift,
    Transport,
    Empty,
}

impl ChannelFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BotWall => "bot_wall",
            Self::RateLimited => "rate_limited",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::UpstreamError => "upstream_error",
            Self::RedirectBlocked => "redirect_blocked",
            Self::SchemaDrift => "schema_drift",
            Self::Transport => "transport",
            Self::Empty => "empty",
        }
    }

    pub(super) fn cli_error_kind(self) -> &'static str {
        match self {
            Self::BotWall | Self::Forbidden | Self::RedirectBlocked => "blocked",
            Self::RateLimited => "rate_limited",
            Self::NotFound => "not_found",
            Self::SchemaDrift => "parse_error",
            Self::UpstreamError | Self::Transport => "transport",
            Self::Empty => "empty",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChannelFailure {
    pub kind: ChannelFailureKind,
    pub status: Option<u16>,
    pub detail: String,
}

impl ChannelFailure {
    pub(super) fn new(
        kind: ChannelFailureKind,
        status: Option<u16>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            status,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChannelAttempt {
    pub channel: String,
    pub target: String,
    pub status: Option<u16>,
    pub outcome: String,
    pub error_kind: Option<String>,
    pub elapsed_ms: u64,
    pub detail: Option<String>,
}

impl ChannelAttempt {
    pub(super) fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("channel".to_owned(), json!(self.channel));
        map.insert("target".to_owned(), json!(self.target));
        if let Some(status) = self.status {
            map.insert("status".to_owned(), json!(status));
        }
        map.insert("outcome".to_owned(), json!(self.outcome));
        if let Some(kind) = &self.error_kind {
            map.insert("error_kind".to_owned(), json!(kind));
        }
        map.insert("elapsed_ms".to_owned(), json!(self.elapsed_ms));
        if let Some(detail) = &self.detail {
            map.insert("detail".to_owned(), json!(detail));
        }
        Value::Object(map)
    }
}

pub(super) fn attempts_to_json(attempts: &[ChannelAttempt]) -> Value {
    Value::Array(attempts.iter().map(ChannelAttempt::to_json).collect())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XMediaItem {
    pub url: String,
    pub kind: Option<String>,
    pub alt_text: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
}

impl XMediaItem {
    pub(super) fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("url".to_owned(), json!(self.url));
        if let Some(v) = &self.kind {
            map.insert("kind".to_owned(), json!(v));
        }
        if let Some(v) = &self.alt_text {
            map.insert("alt_text".to_owned(), json!(v));
        }
        if let Some(v) = self.width {
            map.insert("width".to_owned(), json!(v));
        }
        if let Some(v) = self.height {
            map.insert("height".to_owned(), json!(v));
        }
        Value::Object(map)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XCardPreview {
    pub title: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub domain: Option<String>,
    pub image_url: Option<String>,
}

impl XCardPreview {
    pub(super) fn to_json(&self) -> Value {
        let mut map = Map::new();
        if let Some(v) = &self.title {
            map.insert("title".to_owned(), json!(v));
        }
        if let Some(v) = &self.description {
            map.insert("description".to_owned(), json!(v));
        }
        if let Some(v) = &self.url {
            map.insert("url".to_owned(), json!(v));
        }
        if let Some(v) = &self.domain {
            map.insert("domain".to_owned(), json!(v));
        }
        if let Some(v) = &self.image_url {
            map.insert("image_url".to_owned(), json!(v));
        }
        Value::Object(map)
    }
}

#[derive(Clone, Debug, Default)]
pub struct XPost {
    pub id: String,
    pub url: String,
    pub author_handle: Option<String>,
    pub author_name: Option<String>,
    pub text: String,
    pub created_at: Option<String>,
    pub created_epoch: Option<i64>,
    pub likes: Option<u64>,
    pub retweets: Option<u64>,
    pub replies: Option<u64>,
    pub views: Option<u64>,
    pub bookmarks: Option<u64>,
    pub quotes_count: Option<u64>,
    pub lang: Option<String>,
    pub in_reply_to_id: Option<String>,
    pub in_reply_to_handle: Option<String>,
    pub conversation_id: Option<String>,
    pub media_urls: Vec<String>,
    pub media_items: Vec<XMediaItem>,
    pub card: Option<XCardPreview>,
    pub mentions: Vec<String>,
    pub hashtags: Vec<String>,
    pub quote: Option<Box<XPost>>,
    pub hydrated: Option<bool>,
    pub(super) author_profile: Option<XUserProfile>,
    pub source_channel: Option<String>,
    pub kind: Option<String>,
    pub all_terms_matched: Option<bool>,
    pub term_coverage: Option<f64>,
    pub matched_terms: Vec<String>,
}

impl XPost {
    pub(super) fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".to_owned(), json!(self.id));
        map.insert("url".to_owned(), json!(self.url));
        if let Some(v) = &self.author_handle {
            map.insert("author_handle".to_owned(), json!(v));
        }
        if let Some(v) = &self.author_name {
            map.insert("author_name".to_owned(), json!(v));
        }
        map.insert("text".to_owned(), json!(self.text));
        if let Some(v) = &self.created_at {
            map.insert("created_at".to_owned(), json!(v));
        }
        if let Some(v) = self.likes {
            map.insert("likes".to_owned(), json!(v));
        }
        if let Some(v) = self.retweets {
            map.insert("retweets".to_owned(), json!(v));
        }
        if let Some(v) = self.replies {
            map.insert("replies".to_owned(), json!(v));
        }
        if let Some(v) = self.views {
            map.insert("views".to_owned(), json!(v));
        }
        if let Some(v) = self.bookmarks {
            map.insert("bookmarks".to_owned(), json!(v));
        }
        if let Some(v) = self.quotes_count {
            map.insert("quotes".to_owned(), json!(v));
        }
        if let Some(v) = &self.lang {
            map.insert("lang".to_owned(), json!(v));
        }
        if let Some(v) = &self.in_reply_to_id {
            map.insert("in_reply_to_id".to_owned(), json!(v));
        }
        if let Some(v) = &self.in_reply_to_handle {
            map.insert("in_reply_to_handle".to_owned(), json!(v));
        }
        if let Some(v) = &self.conversation_id {
            map.insert("conversation_id".to_owned(), json!(v));
        }
        if !self.media_urls.is_empty() {
            map.insert("media_urls".to_owned(), json!(self.media_urls));
        }
        if !self.media_items.is_empty() {
            map.insert(
                "media".to_owned(),
                Value::Array(self.media_items.iter().map(XMediaItem::to_json).collect()),
            );
        }
        if let Some(c) = &self.card {
            map.insert("card".to_owned(), c.to_json());
        }
        if !self.mentions.is_empty() {
            map.insert("mentions".to_owned(), json!(self.mentions));
        }
        if !self.hashtags.is_empty() {
            map.insert("hashtags".to_owned(), json!(self.hashtags));
        }
        if let Some(q) = &self.quote {
            map.insert("quote".to_owned(), q.to_json());
        }
        if let Some(v) = self.hydrated {
            map.insert("hydrated".to_owned(), json!(v));
        }
        if let Some(v) = &self.source_channel {
            map.insert("source_channel".to_owned(), json!(v));
        }
        if let Some(v) = &self.kind {
            map.insert("kind".to_owned(), json!(v));
        }
        if let Some(v) = self.all_terms_matched {
            map.insert("all_terms_matched".to_owned(), json!(v));
        }
        if let Some(v) = self.term_coverage {
            map.insert("term_coverage".to_owned(), json!(v));
        }
        if !self.matched_terms.is_empty() {
            map.insert("matched_terms".to_owned(), json!(self.matched_terms));
        }
        Value::Object(map)
    }
}

#[derive(Clone, Debug, Default)]
pub struct XUserProfile {
    pub handle: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub followers: Option<u64>,
    pub following: Option<u64>,
    pub tweets: Option<u64>,
    pub likes: Option<u64>,
    pub media_count: Option<u64>,
    pub joined: Option<String>,
    pub avatar_url: Option<String>,
}

impl XUserProfile {
    pub(super) fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("handle".to_owned(), json!(self.handle));
        if let Some(v) = &self.name {
            map.insert("name".to_owned(), json!(v));
        }
        if let Some(v) = &self.description {
            map.insert("description".to_owned(), json!(v));
        }
        if let Some(v) = self.followers {
            map.insert("followers".to_owned(), json!(v));
        }
        if let Some(v) = self.following {
            map.insert("following".to_owned(), json!(v));
        }
        if let Some(v) = self.tweets {
            map.insert("tweets".to_owned(), json!(v));
        }
        if let Some(v) = self.likes {
            map.insert("likes".to_owned(), json!(v));
        }
        if let Some(v) = self.media_count {
            map.insert("media_count".to_owned(), json!(v));
        }
        if let Some(v) = &self.joined {
            map.insert("joined".to_owned(), json!(v));
        }
        if let Some(v) = &self.avatar_url {
            map.insert("avatar_url".to_owned(), json!(v));
        }
        Value::Object(map)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct XSearchOptions<'a> {
    pub(super) limit: usize,
    pub(super) provider_url: Option<&'a str>,
    pub(super) no_local_search: bool,
    pub(super) no_decompose: bool,
    pub(super) no_hydrate: bool,
    pub(super) posts_only: bool,
    pub(super) sort: XSearchSort,
    pub(super) min_likes: Option<u64>,
    pub(super) since: Option<&'a str>,
    pub(super) until: Option<&'a str>,
    pub(super) from: Option<&'a str>,
    pub(super) lang: Option<&'a str>,
    pub(super) exclude: &'a [String],
    pub(super) media: Option<&'a str>,
    pub(super) broad: bool,
}

pub(super) fn posts_to_json(posts: &[XPost]) -> Value {
    Value::Array(posts.iter().map(XPost::to_json).collect())
}

#[derive(Clone, Debug, Default)]
pub(super) struct NitterInstanceState {
    pub(super) url: String,
    pub(super) healthy: bool,
    pub(super) latency_ms: Option<u64>,
    pub(super) checked_at_epoch: u64,
    pub(super) last_error: Option<String>,
    pub(super) demoted_until_epoch: Option<u64>,
}

impl NitterInstanceState {
    pub(super) fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("url".to_owned(), json!(self.url));
        map.insert("healthy".to_owned(), json!(self.healthy));
        if let Some(v) = self.latency_ms {
            map.insert("latency_ms".to_owned(), json!(v));
        }
        map.insert("checked_at_epoch".to_owned(), json!(self.checked_at_epoch));
        if let Some(v) = &self.last_error {
            map.insert("last_error".to_owned(), json!(v));
        }
        if let Some(v) = self.demoted_until_epoch {
            map.insert("demoted_until_epoch".to_owned(), json!(v));
        }
        Value::Object(map)
    }

    pub(super) fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            url: v.get("url")?.as_str()?.to_owned(),
            healthy: v.get("healthy")?.as_bool()?,
            latency_ms: v.get("latency_ms").and_then(Value::as_u64),
            checked_at_epoch: v.get("checked_at_epoch")?.as_u64()?,
            last_error: v
                .get("last_error")
                .and_then(Value::as_str)
                .map(str::to_owned),
            demoted_until_epoch: v.get("demoted_until_epoch").and_then(Value::as_u64),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct NitterHealthCache {
    pub(super) version: u32,
    pub(super) instances: BTreeMap<String, NitterInstanceState>,
}

impl NitterHealthCache {
    pub(super) fn to_json(&self) -> Value {
        let mut inst_map = Map::new();
        for (k, v) in &self.instances {
            inst_map.insert(k.clone(), v.to_json());
        }
        json!({
            "version": self.version,
            "instances": Value::Object(inst_map),
        })
    }

    pub(super) fn from_json(v: &Value) -> Option<Self> {
        let version = v.get("version")?.as_u64()? as u32;
        if version != 1 {
            return None;
        }
        let mut instances = BTreeMap::new();
        if let Some(obj) = v.get("instances").and_then(Value::as_object) {
            for (k, val) in obj {
                if let Some(st) = NitterInstanceState::from_json(val) {
                    instances.insert(k.clone(), st);
                }
            }
        }
        Some(Self { version, instances })
    }
}

pub(super) fn typed_ladder_error(
    kind: &str,
    message: impl AsRef<str>,
    hint: impl AsRef<str>,
    elapsed_ms: u64,
    attempts: &[ChannelAttempt],
) -> String {
    common_typed_ladder_error(
        kind,
        message,
        hint,
        Some(elapsed_ms),
        Some(attempts_to_json(attempts)),
    )
}

pub(super) fn resolve_config(common: &XCommonArgs) -> Result<XConfig, String> {
    if common.md && common.format.is_some() {
        return Err(typed_error(
            "invalid_arguments",
            "--md cannot be combined with --format",
            "Pass either --md or --format <json|md|text>",
        ));
    }
    if common.timeout == 0 {
        return Err(typed_error(
            "invalid_arguments",
            "--timeout must be greater than 0",
            "Pass a positive timeout in seconds (e.g. --timeout 15)",
        ));
    }

    let format = if common.md {
        XOutputFormat::Md
    } else {
        common.format.unwrap_or(XOutputFormat::Json)
    };

    let fx_base_url = common
        .fx_base_url
        .clone()
        .or_else(|| env_non_empty("RUSTSCRAPLING_X_FXEMBED_URL"))
        .unwrap_or_else(|| DEFAULT_FXEMBED_BASE.to_owned())
        .trim_end_matches('/')
        .to_owned();
    validate_base_url(&fx_base_url, "fx_base_url")?;

    let syndication_url = common
        .syndication_url
        .clone()
        .or_else(|| env_non_empty("RUSTSCRAPLING_X_SYNDICATION_URL"))
        .unwrap_or_else(|| DEFAULT_SYNDICATION_URL.to_owned())
        .trim_end_matches('/')
        .to_owned();
    validate_base_url(&syndication_url, "syndication_url")?;

    let yahoo_realtime_base_url = common
        .yahoo_realtime_url
        .clone()
        .or_else(|| env_non_empty("RUSTSCRAPLING_YAHOO_REALTIME_BASE_URL"))
        .unwrap_or_else(|| yahoo_realtime::DEFAULT_YAHOO_REALTIME_BASE.to_owned())
        .trim_end_matches('/')
        .to_owned();
    validate_base_url(&yahoo_realtime_base_url, "yahoo_realtime_base_url")?;

    let nitter_explicit = common.nitter_instances.is_some()
        || common.nitter_instances_file.is_some()
        || env_non_empty("RUSTSCRAPLING_X_NITTER_INSTANCES").is_some()
        || env_non_empty("RUSTSCRAPLING_X_NITTER_INSTANCES_FILE").is_some();
    let nitter_instances = resolve_nitter_instances(common)?;

    let cache_path = common
        .cache_path
        .clone()
        .or_else(|| env_non_empty("RUSTSCRAPLING_X_NITTER_CACHE_PATH").map(PathBuf::from))
        .unwrap_or_else(default_nitter_cache_path);

    let max_body_bytes = env_non_empty("RUSTSCRAPLING_X_MAX_BODY_BYTES")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_BODY_BYTES);

    let vx_base_url = env_non_empty("RUSTSCRAPLING_X_VXTWITTER_URL")
        .map(|s| s.trim_end_matches('/').to_owned())
        .or_else(|| {
            if fx_base_url.contains("127.0.0.1") || fx_base_url.contains("localhost") {
                None
            } else {
                Some(DEFAULT_VXTWITTER_BASE.to_owned())
            }
        });
    if let Some(ref vx) = vx_base_url {
        validate_base_url(vx, "vx_base_url")?;
    }

    let hedge_delay_ms = env_non_empty("RUSTSCRAPLING_X_HEDGE_DELAY_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_X_HEDGE_DELAY_MS);

    Ok(XConfig {
        fx_base_url,
        syndication_url,
        vx_base_url,
        yahoo_realtime_base_url,
        hedge_delay_ms,
        nitter_instances,
        nitter_explicit,
        cache_path,
        timeout: Duration::from_secs(common.timeout),
        direct: common.direct,
        max_body_bytes,
        wrap_untrusted: !common.no_wrap_untrusted,
        format,
        out: common.out.clone(),
        max_chars: common.max_chars,
        allow_empty: common.allow_empty,
    })
}

pub(super) fn default_nitter_cache_path() -> PathBuf {
    std::env::temp_dir().join("rustscrapling_nitter_health_cache.json")
}

pub(super) fn resolve_nitter_instances(common: &XCommonArgs) -> Result<Vec<String>, String> {
    let raw_list = if let Some(csv) = &common.nitter_instances {
        parse_instance_csv(csv)
    } else if let Some(path) = &common.nitter_instances_file {
        load_instances_from_file(path)?
    } else if let Some(csv) = env_non_empty("RUSTSCRAPLING_X_NITTER_INSTANCES") {
        parse_instance_csv(&csv)
    } else if let Some(path) = env_non_empty("RUSTSCRAPLING_X_NITTER_INSTANCES_FILE") {
        load_instances_from_file(Path::new(&path))?
    } else {
        DEFAULT_NITTER_INSTANCES
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in raw_list {
        let trimmed = item.trim().trim_end_matches('/');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_owned()
        } else {
            format!("https://{trimmed}")
        };
        validate_base_url(&normalized, "nitter_instance")?;
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    Ok(out)
}

pub(super) fn parse_instance_csv(raw: &str) -> Vec<String> {
    raw.split([',', '\n', ';'])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn load_instances_from_file(path: &Path) -> Result<Vec<String>, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        typed_error(
            "io",
            format!("reading nitter instances file {}: {e}", path.display()),
            "Verify the file path and permissions",
        )
    })?;
    let trimmed = raw.trim();
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let val: Value = serde_json::from_str(trimmed).map_err(|e| {
            typed_error(
                "invalid_arguments",
                format!("parsing nitter instances JSON {}: {e}", path.display()),
                "Use a JSON array of URLs, {\"instances\": [...]}, or one URL per line",
            )
        })?;
        let arr = val
            .as_array()
            .or_else(|| val.get("instances").and_then(Value::as_array))
            .ok_or_else(|| {
                typed_error(
                    "invalid_arguments",
                    format!(
                        "nitter instances JSON {} must be an array or have an 'instances' array",
                        path.display()
                    ),
                    "Provide a JSON array of instance URLs",
                )
            })?;
        return Ok(arr
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .or_else(|| v.get("url").and_then(Value::as_str))
                    .map(str::to_owned)
            })
            .collect());
    }
    Ok(trimmed.lines().map(str::to_owned).collect())
}

// ---------------------------------------------------------------------------
// Entry Point
// ---------------------------------------------------------------------------

pub fn run(args: XArgs) -> Result<(), String> {
    let cfg = resolve_config(&args.common)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            typed_error(
                "runtime",
                format!("tokio runtime init failed: {e}"),
                "Retry",
            )
        })?;

    if let XAction::Doctor { probe } = &args.action {
        let base_report = doctor::collect_x_backends_health_from_xconfig(&cfg);
        let report = if *probe {
            rt.block_on(doctor::probe_x_backends_health(
                base_report,
                cfg.timeout,
                cfg.direct,
            ))
        } else {
            base_report
        };
        let rendered = match cfg.format {
            XOutputFormat::Json => {
                serde_json::to_string_pretty(&report.to_json()).map_err(|e| e.to_string())? + "\n"
            }
            XOutputFormat::Md | XOutputFormat::Text => report.to_text(),
        };
        if let Some(out_path) = &cfg.out {
            if let Some(parent) = out_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("creating output directory: {e}"))?;
                }
            }
            std::fs::write(out_path, &rendered)
                .map_err(|e| format!("writing X doctor report to {}: {e}", out_path.display()))?;
        } else {
            print!("{rendered}");
        }
        return Ok(());
    }

    let payload = rt.block_on(async move {
        match &args.action {
            XAction::Doctor { .. } => unreachable!("handled above"),
            XAction::Read {
                target,
                unroll,
                max_thread,
            } => run_read(&cfg, target, *unroll, *max_thread).await,
            XAction::Comments {
                target,
                count,
                cursor,
                max_pages,
            } => run_comments(&cfg, target, *count, cursor.as_deref(), *max_pages).await,
            XAction::Profile {
                handle,
                count,
                no_replies,
                provider_url,
                no_local_search,
            } => {
                run_profile(
                    &cfg,
                    handle,
                    *count,
                    !no_replies,
                    provider_url.as_deref(),
                    *no_local_search,
                )
                .await
            }
            XAction::Search {
                query,
                limit,
                provider_url,
                no_local_search,
                no_decompose,
                no_hydrate,
                posts_only,
                sort,
                min_likes,
                since,
                until,
                from,
                lang,
                exclude,
                media,
                broad,
            } => {
                let opts = XSearchOptions {
                    limit: *limit,
                    provider_url: provider_url.as_deref(),
                    no_local_search: *no_local_search,
                    no_decompose: *no_decompose,
                    no_hydrate: *no_hydrate,
                    posts_only: *posts_only,
                    sort: *sort,
                    min_likes: *min_likes,
                    since: since.as_deref(),
                    until: until.as_deref(),
                    from: from.as_deref(),
                    lang: lang.as_deref(),
                    exclude: exclude.as_slice(),
                    media: media.as_deref(),
                    broad: *broad,
                };
                run_search(&cfg, query, &opts).await
            }
            XAction::Trends {
                limit,
                lang,
                region,
            } => commands::run_trends(&cfg, *limit, lang.as_deref(), region.as_deref()).await,
        }
    })?;

    let cfg_out = resolve_config(&args.common)?;
    emit_output(&cfg_out, &payload)
}
