//! Login-free emerging SNS & collective-intelligence source adapters (Issue #306).
//!
//! Pure-HTTP, no-auth adapters for public protocols and feeds:
//! - `bluesky` (`bsky`): AT Protocol public AppView API (`public.api.bsky.app`)
//!   for post search, author profiles, and post threads.
//! - `mastodon` (`fedi`): Fediverse / Mastodon public REST API for hashtag
//!   timelines, public timelines, status search, and status threads.
//! - `telegram` (`tg`): Public channel lightweight HTML preview (`t.me/s/<channel>`).
//! - `hatena` (`hatebu`): Hatena Bookmark Entry JSONLite API for collective-intelligence
//!   bookmark counts and comments on any URL.
//! - `zenn`: Public Zenn RSS feeds (trending, topic, or user).
//! - `note`: Public note.com RSS feeds (creator or hashtag).
//! - `qiita`: Public Qiita API v2 (search) and Atom feeds (tag or user).
//! - `substack`: Public Substack publication RSS feeds.
//!
//! Cross-cutting guarantees:
//! - Untrusted content wrapping (`<<<RUSTSCRAPLING_UNTRUSTED_CONTENT ...>>>`) with
//!   case-insensitive marker collision escaping and control/bidi-character stripping.
//! - Same-host HTTPS redirect enforcement (loopback HTTP allowed for local mocks)
//!   and 4 MiB response body cap.
//! - Explicit endpoint override via `--base-url` or per-platform environment variables
//!   (`RUSTSCRAPLING_BLUESKY_BASE_URL`, `RUSTSCRAPLING_MASTODON_BASE_URL`,
//!   `RUSTSCRAPLING_TELEGRAM_BASE_URL`, `RUSTSCRAPLING_HATENA_BASE_URL`,
//!   `RUSTSCRAPLING_ZENN_BASE_URL`, `RUSTSCRAPLING_NOTE_BASE_URL`,
//!   `RUSTSCRAPLING_QIITA_BASE_URL`, `RUSTSCRAPLING_SUBSTACK_BASE_URL`).
//! - Unified `schema_version: 1` JSON, Markdown (`--format md` / `--md`), and Text outputs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand, ValueEnum};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest, HttpResponse};
use serde_json::{json, Map, Value};
use url::Url;

use crate::policy;
use crate::sources_common::{
    classify_status_kind, decode_response_text, decode_xml_entities, decode_xml_entities_cow,
    decode_xml_entity_char, env_non_empty, extract_structured_page_post, extract_xml_attr_raw,
    extract_xml_blocks_limit, extract_xml_tag, find_ascii_ci, is_loopback_host, resolve_base_url,
    response_header, sanitize_untrusted_in_place, strip_cdata, typed_error,
    validate_redirect_target as common_validate_redirect_target, SourceErrorKind,
};
#[allow(unused_imports)]
pub use crate::sources_common::{
    escape_untrusted_markers, sanitize_and_wrap_untrusted, strip_control_chars,
};

const DEFAULT_BLUESKY_BASE: &str = "https://public.api.bsky.app";
const DEFAULT_MASTODON_BASE: &str = "https://mastodon.social";
const DEFAULT_TELEGRAM_BASE: &str = "https://t.me";
const DEFAULT_HATENA_BASE: &str = "https://b.hatena.ne.jp";
const DEFAULT_ZENN_BASE: &str = "https://zenn.dev";
const DEFAULT_NOTE_BASE: &str = "https://note.com";
const DEFAULT_QIITA_BASE: &str = "https://qiita.com";

pub const BLUESKY_BASE_ENV: &str = "RUSTSCRAPLING_BLUESKY_BASE_URL";
pub const MASTODON_BASE_ENV: &str = "RUSTSCRAPLING_MASTODON_BASE_URL";
pub const TELEGRAM_BASE_ENV: &str = "RUSTSCRAPLING_TELEGRAM_BASE_URL";
pub const HATENA_BASE_ENV: &str = "RUSTSCRAPLING_HATENA_BASE_URL";
pub const ZENN_BASE_ENV: &str = "RUSTSCRAPLING_ZENN_BASE_URL";
pub const NOTE_BASE_ENV: &str = "RUSTSCRAPLING_NOTE_BASE_URL";
pub const QIITA_BASE_ENV: &str = "RUSTSCRAPLING_QIITA_BASE_URL";
pub const SUBSTACK_BASE_ENV: &str = "RUSTSCRAPLING_SUBSTACK_BASE_URL";

const DEFAULT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024; // 4 MiB
const MAX_REDIRECTS: usize = 5;
const SOCIAL_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 RustScrapling/0.1";

const BOT_WALL_MARKERS: &[&str] = &[
    "just a moment...",
    "cf-browser-verification",
    "/cdn-cgi/challenge-platform/",
    "challenges.cloudflare.com/turnstile",
    "anubis_challenge",
    "techaro.lol/anubis",
    "verify you are human",
];

// ---------------------------------------------------------------------------
// CLI Arguments
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SocialOutputFormat {
    Json,
    Md,
    Text,
}

#[derive(Clone, Debug, Args)]
pub struct SocialCommonArgs {
    /// Output format (JSON is the default for agents; `--md` shorthand supported).
    #[arg(long, value_enum, global = true, default_value_t = SocialOutputFormat::Json)]
    pub format: SocialOutputFormat,
    /// Save full output to a file and print a compact JSON receipt to stdout.
    #[arg(long, global = true, value_name = "PATH")]
    pub out: Option<PathBuf>,
    /// Maximum Unicode characters printed to stdout (excluding file output).
    #[arg(long, global = true)]
    pub max_chars: Option<usize>,
    /// Per-request HTTP timeout in seconds.
    #[arg(long, global = true, default_value_t = 15)]
    pub timeout: u64,
    /// Direct HTTP without environment proxies.
    #[arg(long, global = true)]
    pub direct: bool,
    /// Override target platform base URL (useful for mirrors or deterministic tests).
    #[arg(long, global = true, value_name = "URL")]
    pub base_url: Option<String>,
    /// Disable untrusted-content boundary markers (control/bidi chars are still stripped).
    #[arg(long, global = true)]
    pub no_wrap_untrusted: bool,
    /// Allow returning exit 0 when 0 items are returned.
    #[arg(long, global = true)]
    pub allow_empty: bool,
}

#[derive(Clone, Debug, Args)]
pub struct SocialArgs {
    #[command(flatten)]
    pub common: SocialCommonArgs,
    #[command(subcommand)]
    pub platform: SocialPlatform,
}

#[derive(Clone, Debug, Subcommand)]
pub enum SocialPlatform {
    /// Query Bluesky via the login-free AT Protocol public AppView API.
    #[command(alias = "bsky")]
    Bluesky {
        #[command(subcommand)]
        action: BlueskyAction,
    },
    /// Query Mastodon / Fediverse instances via the public REST API.
    #[command(alias = "fedi", alias = "fediverse")]
    Mastodon {
        #[command(subcommand)]
        action: MastodonAction,
    },
    /// Fetch posts from a public Telegram channel via lightweight `t.me/s/<channel>` HTML.
    #[command(alias = "tg")]
    Telegram {
        /// Channel handle (`channel`, `@channel`, `https://t.me/channel`, or `https://t.me/s/channel`).
        channel: String,
        /// Maximum number of messages to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Optional message ID cursor (`?before=<ID>`) for older posts.
        #[arg(long)]
        before: Option<u64>,
    },
    /// Fetch Hatena Bookmark entry metadata and collective-intelligence comments for a URL.
    #[command(alias = "hatebu", alias = "hb")]
    Hatena {
        /// Target article URL to look up on Hatena Bookmark.
        url: String,
        /// Maximum number of bookmark comments to return.
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// Include only bookmarks that have a non-empty comment.
        #[arg(long)]
        comments_only: bool,
    },
    /// Fetch Zenn public RSS feeds (trending, topic, or user).
    Zenn {
        /// Optional target: Zenn URL, `@username`, or `topic:<slug>` (defaults to trending feed).
        target: Option<String>,
        /// Fetch a topic feed (`/topics/<slug>/feed`).
        #[arg(long)]
        topic: Option<String>,
        /// Fetch a user feed (`/<username>/feed`).
        #[arg(long)]
        user: Option<String>,
        /// Maximum number of articles to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Fetch note.com public RSS feeds (creator or hashtag).
    Note {
        /// Creator username (`user` / `@user`), `#hashtag`, or full `https://note.com/...` URL.
        target: Option<String>,
        /// Fetch a hashtag feed (`/hashtag/<tag>/rss`).
        #[arg(long)]
        hashtag: Option<String>,
        /// Maximum number of notes to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Fetch Qiita public items (JSON API v2 search or Atom feeds for tags/users).
    Qiita {
        /// Search query (uses `/api/v2/items?query=...`), or omit when using `--tag` / `--user`.
        query: Option<String>,
        /// Fetch tag Atom feed (`/tags/<tag>/feed`).
        #[arg(long)]
        tag: Option<String>,
        /// Fetch user Atom feed (`/<user>/feed`).
        #[arg(long)]
        user: Option<String>,
        /// Maximum number of items to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Fetch Substack publication RSS feed (`https://<pub>.substack.com/feed` or custom URL).
    Substack {
        /// Publication subdomain (`stratechery`), or full publication/feed URL.
        publication: String,
        /// Maximum number of posts to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Extract structured post content from Threads / OGP-heavy JS-gated SNS URLs via pure HTTP.
    #[command(alias = "ogp", alias = "ig")]
    Threads {
        /// Target post or profile URL (e.g. `https://www.threads.net/@user/post/...`).
        url: String,
    },
}

#[derive(Clone, Debug, Subcommand)]
pub enum BlueskyAction {
    /// Search public Bluesky posts (`app.bsky.feed.searchPosts`).
    Search {
        /// Search query string.
        query: String,
        /// Maximum number of posts to return (1..=100).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Sort order (`latest` or `top`).
        #[arg(long, default_value = "latest")]
        sort: String,
    },
    /// Fetch a Bluesky author's recent feed (`app.bsky.feed.getAuthorFeed`).
    #[command(alias = "user", alias = "timeline")]
    Profile {
        /// Bluesky handle (`@alice.bsky.social`, `alice.bsky.social`), DID, or profile URL.
        actor: String,
        /// Maximum number of posts to return (1..=100).
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Fetch a Bluesky post and its conversation thread (`app.bsky.feed.getPostThread`).
    #[command(alias = "post", alias = "read")]
    Thread {
        /// AT URI (`at://did:.../app.bsky.feed.post/...`) or `https://bsky.app/profile/<actor>/post/<rkey>`.
        target: String,
        /// Reply tree traversal depth.
        #[arg(long, default_value_t = 6)]
        depth: usize,
    },
}

#[derive(Clone, Debug, Subcommand)]
pub enum MastodonAction {
    /// Fetch a public hashtag timeline (`/api/v1/timelines/tag/<tag>`).
    #[command(alias = "hashtag")]
    Tag {
        /// Hashtag name (with or without leading `#`).
        tag: String,
        /// Mastodon instance base URL (default: `https://mastodon.social`).
        #[arg(long, value_name = "URL")]
        instance: Option<String>,
        /// Maximum number of statuses to return (1..=40).
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Fetch a public timeline (`/api/v1/timelines/public`).
    Timeline {
        /// Mastodon instance base URL (default: `https://mastodon.social`).
        #[arg(long, value_name = "URL")]
        instance: Option<String>,
        /// Only include local instance statuses (`local=true`).
        #[arg(long)]
        local: bool,
        /// Maximum number of statuses to return (1..=40).
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Search public statuses (`/api/v2/search?type=statuses`).
    Search {
        /// Search query string.
        query: String,
        /// Mastodon instance base URL (default: `https://mastodon.social`).
        #[arg(long, value_name = "URL")]
        instance: Option<String>,
        /// Maximum number of statuses to return (1..=40).
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Fetch a status and its ancestor/descendant thread context.
    #[command(alias = "post", alias = "read")]
    Thread {
        /// Status URL (`https://instance/@user/12345`) or numeric status ID.
        target: String,
        /// Mastodon instance base URL (inferred from URL when omitted).
        #[arg(long, value_name = "URL")]
        instance: Option<String>,
    },
    /// Look up a Mastodon account (`/api/v1/accounts/lookup`) and fetch recent statuses.
    #[command(alias = "user", alias = "account")]
    Profile {
        /// Account handle (`@user`, `user@instance.tld`, or `https://instance/@user`).
        actor: String,
        /// Mastodon instance base URL (inferred from URL/handle when omitted).
        #[arg(long, value_name = "URL")]
        instance: Option<String>,
        /// Maximum number of statuses to return (1..=40).
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

// ---------------------------------------------------------------------------
// Core Data Model & Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SocialMediaItem {
    pub url: String,
    pub kind: Option<String>,
    pub alt_text: Option<String>,
}

impl SocialMediaItem {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("url".to_owned(), json!(self.url));
        if let Some(k) = &self.kind {
            map.insert("kind".to_owned(), json!(k));
        }
        if let Some(alt) = &self.alt_text {
            map.insert("alt_text".to_owned(), json!(alt));
        }
        Value::Object(map)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SocialCard {
    pub title: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub image_url: Option<String>,
}

impl SocialCard {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        if let Some(t) = &self.title {
            map.insert("title".to_owned(), json!(t));
        }
        if let Some(d) = &self.description {
            map.insert("description".to_owned(), json!(d));
        }
        if let Some(u) = &self.url {
            map.insert("url".to_owned(), json!(u));
        }
        if let Some(i) = &self.image_url {
            map.insert("image_url".to_owned(), json!(i));
        }
        Value::Object(map)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SocialItem {
    pub id: String,
    pub platform: String,
    pub url: String,
    pub author: Option<String>,
    pub author_handle: Option<String>,
    pub title: Option<String>,
    pub text: String,
    pub created_at: Option<String>,
    pub tags: Vec<String>,
    pub metrics: BTreeMap<String, Value>,
    pub links: Vec<String>,
    pub media: Vec<SocialMediaItem>,
    pub card: Option<SocialCard>,
    pub quote: Option<Box<SocialItem>>,
    pub in_reply_to: Option<String>,
}

impl SocialItem {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".to_owned(), json!(self.id));
        map.insert("platform".to_owned(), json!(self.platform));
        map.insert("url".to_owned(), json!(self.url));
        if let Some(author) = &self.author {
            map.insert("author".to_owned(), json!(author));
        }
        if let Some(handle) = &self.author_handle {
            map.insert("author_handle".to_owned(), json!(handle));
        }
        if let Some(title) = &self.title {
            map.insert("title".to_owned(), json!(title));
        }
        map.insert("text".to_owned(), json!(self.text));
        if let Some(ts) = &self.created_at {
            map.insert("created_at".to_owned(), json!(ts));
        }
        if let Some(parent) = &self.in_reply_to {
            map.insert("in_reply_to".to_owned(), json!(parent));
        }
        if !self.tags.is_empty() {
            map.insert("tags".to_owned(), json!(self.tags));
        }
        if !self.metrics.is_empty() {
            map.insert("metrics".to_owned(), json!(self.metrics));
        }
        if !self.links.is_empty() {
            map.insert("links".to_owned(), json!(self.links));
        }
        if !self.media.is_empty() {
            map.insert(
                "media".to_owned(),
                Value::Array(self.media.iter().map(SocialMediaItem::to_json).collect()),
            );
        }
        if let Some(card) = &self.card {
            map.insert("card".to_owned(), card.to_json());
        }
        if let Some(quote) = &self.quote {
            map.insert("quote".to_owned(), quote.to_json());
        }
        Value::Object(map)
    }
}

struct SocialConfig {
    timeout: Duration,
    direct: bool,
    base_url: Option<String>,
    wrap_untrusted: bool,
    format: SocialOutputFormat,
    out: Option<PathBuf>,
    max_chars: Option<usize>,
    max_body_bytes: usize,
    allow_empty: bool,
}

fn sanitize_single_item(item: &mut SocialItem, wrap: bool) -> usize {
    let mut collisions = 0usize;
    if wrap {
        let source = if item.url.is_empty() {
            item.platform.as_str()
        } else {
            item.url.as_str()
        };
        let (wrapped_text, c1) = sanitize_and_wrap_untrusted(&item.text, source, true);
        item.text = wrapped_text;
        collisions += c1;

        if let Some(title) = item.title.take() {
            let (wrapped_title, c2) = sanitize_and_wrap_untrusted(&title, source, true);
            item.title = Some(wrapped_title);
            collisions += c2;
        }
    } else {
        collisions += sanitize_untrusted_in_place(&mut item.text);
        if let Some(title) = item.title.as_mut() {
            collisions += sanitize_untrusted_in_place(title);
        }
    }
    if let Some(author) = item.author.as_mut() {
        collisions += sanitize_untrusted_in_place(author);
    }
    if let Some(handle) = item.author_handle.as_mut() {
        collisions += sanitize_untrusted_in_place(handle);
    }
    for tag in &mut item.tags {
        collisions += sanitize_untrusted_in_place(tag);
    }
    for media in &mut item.media {
        if let Some(alt) = media.alt_text.as_mut() {
            collisions += sanitize_untrusted_in_place(alt);
        }
    }
    if let Some(card) = item.card.as_mut() {
        if let Some(t) = card.title.as_mut() {
            collisions += sanitize_untrusted_in_place(t);
        }
        if let Some(d) = card.description.as_mut() {
            collisions += sanitize_untrusted_in_place(d);
        }
    }
    if let Some(quote) = item.quote.as_deref_mut() {
        collisions += sanitize_single_item(quote, wrap);
    }
    collisions
}

fn sanitize_items(items: &mut [SocialItem], wrap: bool) -> usize {
    let mut collisions = 0usize;
    for item in items {
        collisions += sanitize_single_item(item, wrap);
    }
    collisions
}

// ---------------------------------------------------------------------------
// Safe HTTP Fetch (Same-Host HTTPS Redirects + Body Cap + Error Classification)
// ---------------------------------------------------------------------------

/// Enforce same-host and HTTPS-only redirects (loopback HTTP allowed for mocks).
pub fn validate_redirect_target(current: &Url, location: &str) -> Result<Url, String> {
    common_validate_redirect_target(current, current, location).map_err(|msg| {
        typed_error(
            "blocked",
            msg,
            "Same-host HTTPS redirects only are permitted for login-free social adapters",
        )
    })
}

fn build_http_client(timeout: Duration, direct: bool) -> Result<HttpClient, String> {
    let mut opts = HttpOptions {
        retries: 0,
        retry_on_status: false,
        follow_redirects: false,
        timeout,
        connect_timeout: timeout.min(Duration::from_secs(10)),
        read_timeout: timeout,
        max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        direct,
        ip_family_failover: false,
        ..Default::default()
    };
    policy::guard_http(&mut opts);
    HttpClient::new(opts).map_err(|e| {
        typed_error(
            "transport",
            format!("HTTP client initialization failed: {}", e.message),
            "Check proxy settings or pass --direct",
        )
    })
}

/// Bounded-memory, L1-cache-resident case-insensitive bot-wall marker scanner.
/// Lowercases 8 KiB overlapping chunks in-place (avoiding full-body `to_ascii_lowercase()`
/// allocations and skipping redundant UTF-8 re-validation) and searches all markers in L1 cache.
fn find_bot_wall_marker(body: &str) -> Option<&'static str> {
    const CHUNK: usize = 8 * 1024;
    const OVERLAP: usize = 64; // > max BOT_WALL_MARKERS.len() (35)
    let bytes = body.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut window = String::with_capacity(bytes.len().min(CHUNK));
    let mut offset = 0usize;
    while offset < bytes.len() {
        let mut end = (offset + CHUNK).min(bytes.len());
        while end > offset && !body.is_char_boundary(end) {
            end -= 1;
        }
        window.clear();
        window.push_str(&body[offset..end]);
        window.make_ascii_lowercase();
        for &marker in BOT_WALL_MARKERS {
            if window.contains(marker) {
                return Some(marker);
            }
        }
        if end == bytes.len() {
            break;
        }
        let mut next_offset = end.saturating_sub(OVERLAP);
        while next_offset < end && !body.is_char_boundary(next_offset) {
            next_offset += 1;
        }
        offset = next_offset;
    }
    None
}

fn classify_response_error(resp: &HttpResponse, body: &str) -> Option<String> {
    for (k, v) in &resp.headers {
        if k.eq_ignore_ascii_case("cf-mitigated") && find_ascii_ci(v, "challenge").is_some() {
            return Some(typed_error(
                "blocked",
                format!("Bot-wall challenge detected (HTTP {})", resp.status),
                "Try an alternate instance/mirror or retry later",
            ));
        }
    }
    if resp.status != 200 || find_ascii_ci(body, "<html").is_some() {
        if let Some(marker) = find_bot_wall_marker(body) {
            return Some(typed_error(
                "blocked",
                format!(
                    "Bot-wall detected (marker '{marker}', HTTP {})",
                    resp.status
                ),
                "Try an alternate instance/mirror or retry later",
            ));
        }
    }
    if (200..=299).contains(&resp.status) {
        return None;
    }
    let kind = classify_status_kind(resp.status, false);
    let (msg, hint) = match resp.status {
        429 => (
            "HTTP 429 Too Many Requests".to_owned(),
            "Wait briefly and retry, or specify another instance via --base-url",
        ),
        401 | 403 => (
            format!("HTTP {} Forbidden", resp.status),
            "Public endpoint refused access; check target visibility or --base-url",
        ),
        404 => (
            "HTTP 404 Not Found".to_owned(),
            "Verify the handle, channel, topic, or URL exists",
        ),
        status => (
            format!("Upstream returned HTTP {status}"),
            "Retry later or override the endpoint with --base-url",
        ),
    };
    Some(typed_error(kind.as_str(), msg, hint))
}

async fn fetch_checked(
    client: &HttpClient,
    url_str: &str,
    accept: &str,
    max_body_bytes: usize,
) -> Result<(String, String), String> {
    let mut current = Url::parse(url_str).map_err(|e| {
        typed_error(
            "invalid_request",
            format!("Invalid URL '{url_str}': {e}"),
            "Provide a valid HTTP(S) URL or --base-url",
        )
    })?;

    if current.scheme() == "http" && !is_loopback_host(current.host_str().unwrap_or("")) {
        return Err(typed_error(
            "invalid_request",
            format!("Refusing non-HTTPS remote URL '{url_str}'"),
            "Use https:// for remote hosts (http:// is allowed only on loopback)",
        ));
    }

    for _ in 0..=MAX_REDIRECTS {
        let req = HttpRequest::new("GET", current.as_str())
            .header("User-Agent", SOCIAL_USER_AGENT)
            .header("Accept", accept)
            .header("Accept-Language", "ja,en-US;q=0.9,en;q=0.8");
        let resp = client.request(req).await.map_err(|e| {
            typed_error(
                e.kind.as_str(),
                format!("HTTP request to {} failed: {}", current, e.message),
                "Check network connectivity, --timeout, or --direct",
            )
        })?;

        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = response_header(&resp, "location") else {
                return Err(typed_error(
                    "blocked",
                    format!("HTTP {} redirect missing Location header", resp.status),
                    "Check upstream endpoint",
                ));
            };
            current = validate_redirect_target(&current, loc)?;
            continue;
        }

        if resp.body.len() > max_body_bytes {
            return Err(typed_error(
                "transport",
                format!(
                    "Response body ({} bytes) exceeded cap ({} bytes)",
                    resp.body.len(),
                    max_body_bytes
                ),
                "Reduce --limit or target a smaller feed",
            ));
        }

        let decoded = decode_response_text(&resp);
        if let Some(err) = classify_response_error(&resp, &decoded) {
            return Err(err);
        }
        return Ok((current.to_string(), decoded));
    }

    Err(typed_error(
        "blocked",
        format!("Exceeded maximum redirects ({MAX_REDIRECTS})"),
        "Check the target URL or --base-url",
    ))
}

// ---------------------------------------------------------------------------
// Text / HTML / XML Helpers
// ---------------------------------------------------------------------------

/// Find the closing `>` of an HTML/XML tag starting after `<`, respecting quoted attributes.
#[inline]
fn find_tag_close(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start;
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Single-pass HTML fragment text extractor (optionally collecting http/https `<a href>` links).
fn html_fragment_to_text_impl(html: &str, mut collect_links: Option<&mut Vec<String>>) -> String {
    if collect_links.is_none() && !html.contains('<') && !html.contains('&') {
        return collapse_blank_lines(html.trim());
    }
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut raw = String::with_capacity(len);
    let mut pos = 0usize;

    while pos < len {
        let mut next = pos;
        while next < len && bytes[next] != b'<' && bytes[next] != b'&' {
            next += 1;
        }
        if next > pos {
            raw.push_str(&html[pos..next]);
        }
        if next >= len {
            break;
        }
        if bytes[next] == b'&' {
            let after = &html[next + 1..];
            let bound = after.len().min(12);
            if let Some(semi) = after.as_bytes()[..bound].iter().position(|&b| b == b';') {
                if let Some(ch) = decode_xml_entity_char(&after[..semi]) {
                    raw.push(ch);
                    pos = next + 1 + semi + 1;
                    continue;
                }
            }
            raw.push('&');
            pos = next + 1;
            continue;
        }
        let rest = &html[next..];
        if let Some(after_comment) = rest.strip_prefix("<!--") {
            if let Some(end_rel) = after_comment.find("-->") {
                pos = next + 4 + end_rel + 3;
            } else {
                break;
            }
            continue;
        }
        let Some(gt) = find_tag_close(html, next + 1) else {
            raw.push_str(&html[next..]);
            break;
        };
        let inside = &html[next + 1..gt];
        let trimmed = inside.trim_start();
        let is_close = trimmed.starts_with('/');
        let name_part = if is_close {
            trimmed[1..].trim_start()
        } else {
            trimmed
        };
        let name_end = name_part
            .as_bytes()
            .iter()
            .position(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'/'))
            .unwrap_or(name_part.len());
        let tag_name = &name_part[..name_end];

        if !is_close {
            if tag_name.eq_ignore_ascii_case("br") {
                raw.push('\n');
            } else if tag_name.eq_ignore_ascii_case("a") {
                if let Some(links) = collect_links.as_deref_mut() {
                    if let Some(href_raw) = extract_xml_attr_raw(&name_part[name_end..], "href") {
                        let href = decode_xml_entities_cow(href_raw);
                        if (href.starts_with("http://") || href.starts_with("https://"))
                            && !links.iter().any(|l| l == href.as_ref())
                        {
                            links.push(href.into_owned());
                        }
                    }
                }
            } else if !inside.trim_end().ends_with('/') {
                if tag_name.eq_ignore_ascii_case("script") {
                    if let Some(end_rel) = find_ascii_ci(&html[gt + 1..], "</script>") {
                        pos = gt + 1 + end_rel + "</script>".len();
                        continue;
                    }
                } else if tag_name.eq_ignore_ascii_case("style") {
                    if let Some(end_rel) = find_ascii_ci(&html[gt + 1..], "</style>") {
                        pos = gt + 1 + end_rel + "</style>".len();
                        continue;
                    }
                }
            }
        } else if tag_name.eq_ignore_ascii_case("p") {
            raw.push_str("\n\n");
        } else if tag_name.eq_ignore_ascii_case("li") || tag_name.eq_ignore_ascii_case("div") {
            raw.push('\n');
        }
        pos = gt + 1;
    }

    collapse_blank_lines(raw.trim())
}

/// Convert short HTML fragments (Mastodon status content, RSS descriptions, Telegram messages)
/// into clean plain text while preserving paragraph/line breaks.
pub fn html_fragment_to_text(html: &str) -> String {
    html_fragment_to_text_impl(html, None)
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut has_any = false;
    let mut pending_blank = false;
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if has_any {
                pending_blank = true;
            }
        } else {
            if has_any {
                out.push('\n');
                if pending_blank {
                    out.push('\n');
                }
            }
            out.push_str(trimmed);
            has_any = true;
            pending_blank = false;
        }
    }
    out
}

#[inline]
fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Validate that a feed response looks like RSS/Atom XML rather than an HTML
/// soft-404 or error page.
fn validate_rss_or_atom_xml(xml: &str, platform: &str) -> Result<(), String> {
    let trimmed = xml.trim_start_matches('\u{feff}').trim_start();
    let end = trimmed
        .char_indices()
        .nth(512)
        .map(|(idx, _)| idx)
        .unwrap_or(trimmed.len());
    let prefix = &trimmed[..end];
    let has_feed_root = find_ascii_ci(prefix, "<rss").is_some()
        || find_ascii_ci(prefix, "<feed").is_some()
        || find_ascii_ci(prefix, "<rdf:rdf").is_some()
        || find_ascii_ci(prefix, "<channel>").is_some();
    let is_html =
        starts_with_ascii_ci(prefix, "<!doctype html") || starts_with_ascii_ci(prefix, "<html");
    if is_html || (!has_feed_root && !starts_with_ascii_ci(prefix, "<?xml")) {
        return Err(typed_error(
            SourceErrorKind::ParseError.as_str(),
            format!(
                "{platform} feed endpoint returned non-RSS/Atom content (possible HTML soft-404)"
            ),
            "Verify the handle, topic, publication, or --base-url points to a valid RSS/Atom feed",
        ));
    }
    Ok(())
}

fn ensure_non_empty(
    items: &[SocialItem],
    allow_empty: bool,
    platform: &str,
    hint: &str,
) -> Result<(), String> {
    if items.is_empty() && !allow_empty {
        return Err(typed_error(
            SourceErrorKind::Empty.as_str(),
            format!("{platform} returned 0 items"),
            hint,
        ));
    }
    Ok(())
}

#[inline]
fn decode_xml_raw_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|v| v.strip_suffix("]]>"))
    {
        inner.to_owned()
    } else {
        decode_xml_entities(trimmed)
    }
}

/// Find the closing `</tag>` inside `block` starting at `content_start`, skipping over CDATA.
#[inline]
fn find_xml_tag_close_skip_cdata(block: &str, tag: &str, mut pos: usize) -> Option<usize> {
    let bytes = block.as_bytes();
    let tag_bytes = tag.as_bytes();
    let tlen = tag_bytes.len();
    while let Some(rel) = block[pos..].find('<') {
        let lt = pos + rel;
        let rem = &bytes[lt..];
        if rem.starts_with(b"<![CDATA[") {
            if let Some(cdata_end) = block[lt + 9..].find("]]>") {
                pos = lt + 9 + cdata_end + 3;
                continue;
            }
            return None;
        }
        if rem.len() > 2 + tlen
            && rem[1] == b'/'
            && &rem[2..2 + tlen] == tag_bytes
            && rem[2 + tlen] == b'>'
        {
            return Some(lt);
        }
        pos = lt + 1;
    }
    None
}

/// Parse RSS 2.0 (`<item>`) or Atom (`<entry>`) feeds into unified `SocialItem` records.
pub fn parse_rss_or_atom_feed(xml: &str, platform: &str, limit: usize) -> Vec<SocialItem> {
    if limit == 0 {
        return Vec::new();
    }
    let rss_blocks = extract_xml_blocks_limit(xml, "item", limit);
    if !rss_blocks.is_empty() {
        let mut items = Vec::with_capacity(rss_blocks.len());
        for (idx, block) in rss_blocks.into_iter().enumerate() {
            let mut title: Option<&str> = None;
            let mut link: Option<&str> = None;
            let mut guid: Option<&str> = None;
            let mut note_creator: Option<&str> = None;
            let mut dc_creator: Option<&str> = None;
            let mut author_tag: Option<&str> = None;
            let mut pub_date: Option<&str> = None;
            let mut dc_date: Option<&str> = None;
            let mut content_encoded: Option<&str> = None;
            let mut description: Option<&str> = None;
            let mut tags = Vec::new();

            let bytes = block.as_bytes();
            let mut pos = 0usize;
            while let Some(rel) = block[pos..].find('<') {
                let lt = pos + rel;
                let rem = &block[lt..];
                if let Some(after_cdata) = rem.strip_prefix("<![CDATA[") {
                    if let Some(end) = after_cdata.find("]]>") {
                        pos = lt + 9 + end + 3;
                        continue;
                    }
                    break;
                }
                if let Some(after_comment) = rem.strip_prefix("<!--") {
                    if let Some(end) = after_comment.find("-->") {
                        pos = lt + 4 + end + 3;
                        continue;
                    }
                    break;
                }
                if bytes.get(lt + 1) == Some(&b'/') {
                    if let Some(gt) = block[lt + 2..].find('>') {
                        pos = lt + 2 + gt + 1;
                        continue;
                    }
                    break;
                }
                let Some(gt_rel) = block[lt + 1..].find('>') else {
                    break;
                };
                let gt = lt + 1 + gt_rel;
                let header = &block[lt + 1..gt];
                let name_end = header
                    .as_bytes()
                    .iter()
                    .position(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'/'))
                    .unwrap_or(header.len());
                let tag_name = &header[..name_end];
                let self_closing = bytes[gt - 1] == b'/';
                let content_start = gt + 1;

                let is_interesting = matches!(
                    tag_name,
                    "title"
                        | "link"
                        | "guid"
                        | "note:creatorName"
                        | "dc:creator"
                        | "author"
                        | "pubDate"
                        | "dc:date"
                        | "content:encoded"
                        | "description"
                        | "category"
                );
                if !is_interesting {
                    pos = content_start;
                    continue;
                }
                let (raw_val, next_pos) = if self_closing {
                    ("", content_start)
                } else if let Some(close_pos) =
                    find_xml_tag_close_skip_cdata(block, tag_name, content_start)
                {
                    (
                        &block[content_start..close_pos],
                        close_pos + tag_name.len() + 3,
                    )
                } else {
                    pos = content_start;
                    continue;
                };
                match tag_name {
                    "title" if title.is_none() => title = Some(raw_val),
                    "link" if link.is_none() => link = Some(raw_val),
                    "guid" if guid.is_none() => guid = Some(raw_val),
                    "note:creatorName" if note_creator.is_none() => note_creator = Some(raw_val),
                    "dc:creator" if dc_creator.is_none() => dc_creator = Some(raw_val),
                    "author" if author_tag.is_none() => author_tag = Some(raw_val),
                    "pubDate" if pub_date.is_none() => pub_date = Some(raw_val),
                    "dc:date" if dc_date.is_none() => dc_date = Some(raw_val),
                    "content:encoded" if content_encoded.is_none() => {
                        content_encoded = Some(raw_val)
                    }
                    "description" if description.is_none() => description = Some(raw_val),
                    "category" if !self_closing => {
                        let clean = decode_xml_entities(strip_cdata(raw_val)).trim().to_owned();
                        if !clean.is_empty() && !tags.contains(&clean) {
                            tags.push(clean);
                        }
                    }
                    _ => {}
                }
                pos = next_pos;
            }

            let title = title
                .map(|r| decode_xml_raw_value(r).trim().to_owned())
                .filter(|s| !s.is_empty());
            let link = link
                .map(|r| decode_xml_raw_value(r).trim().to_owned())
                .unwrap_or_default();
            let guid = guid
                .map(|r| decode_xml_raw_value(r).trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if !link.is_empty() {
                        link.clone()
                    } else {
                        format!("{platform}-{}", idx + 1)
                    }
                });
            let author = note_creator
                .or(dc_creator)
                .or(author_tag)
                .map(|r| decode_xml_raw_value(r).trim().to_owned())
                .filter(|s| !s.is_empty());
            let created_at = pub_date
                .or(dc_date)
                .map(|r| decode_xml_raw_value(r).trim().to_owned())
                .filter(|s| !s.is_empty());
            let raw_body = content_encoded
                .or(description)
                .map(decode_xml_raw_value)
                .unwrap_or_default();
            let text = html_fragment_to_text(&raw_body);
            items.push(SocialItem {
                id: guid,
                platform: platform.to_owned(),
                url: link,
                author,
                author_handle: None,
                title,
                text,
                created_at,
                tags,
                metrics: BTreeMap::new(),
                links: Vec::new(),
                ..Default::default()
            });
        }
        return items;
    }

    // Fallback to Atom `<entry>`
    let atom_blocks = extract_xml_blocks_limit(xml, "entry", limit);
    let mut items = Vec::with_capacity(atom_blocks.len());
    for (idx, block) in atom_blocks.into_iter().enumerate() {
        let mut title: Option<&str> = None;
        let mut atom_link: Option<String> = None;
        let mut atom_link_fallback: Option<String> = None;
        let mut url_tag: Option<&str> = None;
        let mut id_tag: Option<&str> = None;
        let mut author_raw: Option<&str> = None;
        let mut published: Option<&str> = None;
        let mut updated: Option<&str> = None;
        let mut content: Option<&str> = None;
        let mut summary: Option<&str> = None;

        let bytes = block.as_bytes();
        let mut pos = 0usize;
        while let Some(rel) = block[pos..].find('<') {
            let lt = pos + rel;
            let rem = &block[lt..];
            if let Some(after_cdata) = rem.strip_prefix("<![CDATA[") {
                if let Some(end) = after_cdata.find("]]>") {
                    pos = lt + 9 + end + 3;
                    continue;
                }
                break;
            }
            if let Some(after_comment) = rem.strip_prefix("<!--") {
                if let Some(end) = after_comment.find("-->") {
                    pos = lt + 4 + end + 3;
                    continue;
                }
                break;
            }
            if bytes.get(lt + 1) == Some(&b'/') {
                if let Some(gt) = block[lt + 2..].find('>') {
                    pos = lt + 2 + gt + 1;
                    continue;
                }
                break;
            }
            let Some(gt_rel) = block[lt + 1..].find('>') else {
                break;
            };
            let gt = lt + 1 + gt_rel;
            let header = &block[lt + 1..gt];
            let name_end = header
                .as_bytes()
                .iter()
                .position(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'/'))
                .unwrap_or(header.len());
            let tag_name = &header[..name_end];
            let self_closing = bytes[gt - 1] == b'/';
            let content_start = gt + 1;

            if tag_name == "link" {
                if atom_link.is_none() {
                    if let Some(href_raw) = extract_xml_attr_raw(&header[name_end..], "href") {
                        let rel_raw = extract_xml_attr_raw(&header[name_end..], "rel");
                        let rel_dec = rel_raw.map(decode_xml_entities_cow);
                        if rel_dec.as_deref().is_none() || rel_dec.as_deref() == Some("alternate") {
                            atom_link = Some(decode_xml_entities(href_raw));
                        } else if atom_link_fallback.is_none() {
                            atom_link_fallback = Some(decode_xml_entities(href_raw));
                        }
                    }
                }
                pos = content_start;
                continue;
            }

            let is_interesting = matches!(
                tag_name,
                "title" | "url" | "id" | "author" | "published" | "updated" | "content" | "summary"
            );
            if !is_interesting {
                pos = content_start;
                continue;
            }
            let (raw_val, next_pos) = if self_closing {
                ("", content_start)
            } else if let Some(close_pos) =
                find_xml_tag_close_skip_cdata(block, tag_name, content_start)
            {
                (
                    &block[content_start..close_pos],
                    close_pos + tag_name.len() + 3,
                )
            } else {
                pos = content_start;
                continue;
            };
            match tag_name {
                "title" if title.is_none() => title = Some(raw_val),
                "url" if url_tag.is_none() => url_tag = Some(raw_val),
                "id" if id_tag.is_none() => id_tag = Some(raw_val),
                "author" if author_raw.is_none() => author_raw = Some(raw_val),
                "published" if published.is_none() => published = Some(raw_val),
                "updated" if updated.is_none() => updated = Some(raw_val),
                "content" if content.is_none() => content = Some(raw_val),
                "summary" if summary.is_none() => summary = Some(raw_val),
                _ => {}
            }
            pos = next_pos;
        }

        let title = title
            .map(|r| decode_xml_raw_value(r).trim().to_owned())
            .filter(|s| !s.is_empty());
        let link = atom_link
            .or(atom_link_fallback)
            .or_else(|| url_tag.map(decode_xml_raw_value))
            .unwrap_or_default();
        let id = id_tag
            .map(|r| decode_xml_raw_value(r).trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if !link.is_empty() {
                    link.clone()
                } else {
                    format!("{platform}-{}", idx + 1)
                }
            });
        let author = author_raw
            .and_then(|a| extract_xml_tag(a, "name").or_else(|| Some(decode_xml_raw_value(a))))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let created_at = published
            .or(updated)
            .map(|r| decode_xml_raw_value(r).trim().to_owned())
            .filter(|s| !s.is_empty());
        let raw_body = content
            .or(summary)
            .map(decode_xml_raw_value)
            .unwrap_or_default();
        let text = html_fragment_to_text(&raw_body);
        items.push(SocialItem {
            id,
            platform: platform.to_owned(),
            url: link,
            author,
            author_handle: None,
            title,
            text,
            created_at,
            tags: Vec::new(),
            metrics: BTreeMap::new(),
            links: Vec::new(),
            ..Default::default()
        });
    }
    items
}

fn freshest_timestamp(items: &[SocialItem]) -> Option<String> {
    items
        .iter()
        .filter_map(|i| i.created_at.as_deref())
        .filter(|s| !s.is_empty())
        .max()
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// 1. Bluesky (AT Protocol Public AppView API)
// ---------------------------------------------------------------------------

pub fn normalize_bluesky_actor(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(url) = Url::parse(trimmed) {
        let segments: Vec<&str> = url
            .path_segments()
            .map(|s| s.filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();
        if segments.len() >= 2 && segments[0] == "profile" {
            return segments[1].trim_start_matches('@').to_owned();
        }
    }
    trimmed.trim_start_matches('@').to_owned()
}

pub fn normalize_bluesky_post_uri(target: &str) -> Result<String, String> {
    let trimmed = target.trim();
    if trimmed.starts_with("at://") {
        return Ok(trimmed.to_owned());
    }
    if let Ok(url) = Url::parse(trimmed) {
        let segments: Vec<&str> = url
            .path_segments()
            .map(|s| s.filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();
        if segments.len() >= 4 && segments[0] == "profile" && segments[2] == "post" {
            let actor = segments[1].trim_start_matches('@');
            let rkey = segments[3];
            return Ok(format!("at://{actor}/app.bsky.feed.post/{rkey}"));
        }
    }
    Err(typed_error(
        "invalid_request",
        format!("Could not parse Bluesky post target '{target}'"),
        "Pass an AT URI (at://did:.../app.bsky.feed.post/<rkey>) or https://bsky.app/profile/<handle>/post/<rkey>",
    ))
}

fn bsky_uri_to_web_url(uri: &str, handle: Option<&str>) -> String {
    // at://<repo>/app.bsky.feed.post/<rkey>
    if let Some(rest) = uri.strip_prefix("at://") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() >= 3 && parts[1] == "app.bsky.feed.post" {
            let actor = handle.filter(|h| !h.is_empty()).unwrap_or(parts[0]);
            return format!("https://bsky.app/profile/{actor}/post/{}", parts[2]);
        }
    }
    uri.to_owned()
}

fn parse_bluesky_embedded_record(rec: &Value) -> Option<SocialItem> {
    // Handle `app.bsky.embed.record#viewRecord` (nested inside `embed.record` or `embed.record.record`)
    let target = if rec.get("record").is_some_and(Value::is_object) && rec.get("value").is_none() {
        rec.get("record")?
    } else {
        rec
    };
    let uri = target.get("uri").and_then(Value::as_str)?;
    let value = target.get("value").or_else(|| target.get("record"))?;
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let created_at = value
        .get("createdAt")
        .and_then(Value::as_str)
        .or_else(|| target.get("indexedAt").and_then(Value::as_str))
        .map(str::to_owned);
    let author_obj = target.get("author");
    let handle = author_obj
        .and_then(|a| a.get("handle"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let display_name = author_obj
        .and_then(|a| a.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let url = bsky_uri_to_web_url(uri, handle.as_deref());
    let mut metrics = BTreeMap::new();
    for (src, dst) in [
        ("likeCount", "likes"),
        ("repostCount", "reposts"),
        ("replyCount", "replies"),
        ("quoteCount", "quotes"),
    ] {
        if let Some(v) = target.get(src).and_then(Value::as_u64) {
            metrics.insert(dst.to_owned(), json!(v));
        }
    }
    Some(SocialItem {
        id: uri.to_owned(),
        platform: "bluesky".to_owned(),
        url,
        author: display_name.or_else(|| handle.clone()),
        author_handle: handle.map(|h| format!("@{h}")),
        text,
        created_at,
        metrics,
        ..Default::default()
    })
}

fn extract_bluesky_embed(
    embed: &Value,
    links: &mut Vec<String>,
    media: &mut Vec<SocialMediaItem>,
    card: &mut Option<SocialCard>,
    quote: &mut Option<Box<SocialItem>>,
) {
    // Images embed (`app.bsky.embed.images#view`)
    if let Some(images) = embed.get("images").and_then(Value::as_array) {
        for img in images {
            let url = img
                .get("fullsize")
                .or_else(|| img.get("thumb"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !url.is_empty() {
                let alt_text = img
                    .get("alt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                media.push(SocialMediaItem {
                    url: url.to_owned(),
                    kind: Some("image".to_owned()),
                    alt_text,
                });
            }
        }
    }

    // Video embed (`app.bsky.embed.video#view`)
    if let Some(playlist) = embed
        .get("playlist")
        .or_else(|| embed.get("thumbnail"))
        .and_then(Value::as_str)
    {
        if !playlist.is_empty() {
            media.push(SocialMediaItem {
                url: playlist.to_owned(),
                kind: Some("video".to_owned()),
                alt_text: embed
                    .get("alt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            });
        }
    }

    // External card (`app.bsky.embed.external#view`)
    if let Some(ext) = embed.get("external").and_then(Value::as_object) {
        let uri = ext
            .get("uri")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref u) = uri {
            if !links.iter().any(|l| l == u) {
                links.push(u.clone());
            }
        }
        let title = ext
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let description = ext
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let image_url = ext
            .get("thumb")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if card.is_none() && (title.is_some() || description.is_some() || uri.is_some()) {
            *card = Some(SocialCard {
                title,
                description,
                url: uri,
                image_url,
            });
        }
    }

    // Quoted record (`app.bsky.embed.record#view`)
    if quote.is_none() {
        if let Some(rec) = embed.get("record") {
            if let Some(q) = parse_bluesky_embedded_record(rec) {
                *quote = Some(Box::new(q));
            }
        }
    }

    // Combined `app.bsky.embed.recordWithMedia#view`
    if let Some(inner_media) = embed.get("media") {
        extract_bluesky_embed(inner_media, links, media, card, quote);
    }
}

pub fn parse_bluesky_post_view(post: &Value) -> Option<SocialItem> {
    let uri = post.get("uri").and_then(Value::as_str).unwrap_or("");
    let record = post.get("record")?;
    let text = record
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let created_at = record
        .get("createdAt")
        .and_then(Value::as_str)
        .or_else(|| post.get("indexedAt").and_then(Value::as_str))
        .map(str::to_owned);
    let in_reply_to = record
        .get("reply")
        .and_then(|r| r.get("parent"))
        .and_then(|p| p.get("uri"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let author_obj = post.get("author");
    let handle = author_obj
        .and_then(|a| a.get("handle"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let display_name = author_obj
        .and_then(|a| a.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let url = bsky_uri_to_web_url(uri, handle.as_deref());

    let mut metrics = BTreeMap::new();
    for (src, dst) in [
        ("likeCount", "likes"),
        ("repostCount", "reposts"),
        ("replyCount", "replies"),
        ("quoteCount", "quotes"),
    ] {
        if let Some(v) = post.get(src).and_then(Value::as_u64) {
            metrics.insert(dst.to_owned(), Value::Number(v.into()));
        }
    }

    let mut links = Vec::new();
    let mut media = Vec::new();
    let mut card = None;
    let mut quote = None;
    if let Some(embed) = post.get("embed") {
        extract_bluesky_embed(embed, &mut links, &mut media, &mut card, &mut quote);
    }

    let mut tags = Vec::new();
    if let Some(facets) = record.get("facets").and_then(Value::as_array) {
        for facet in facets {
            if let Some(features) = facet.get("features").and_then(Value::as_array) {
                for feat in features {
                    if let Some(tag) = feat.get("tag").and_then(Value::as_str) {
                        if !tags.iter().any(|t| t == tag) {
                            tags.push(tag.to_owned());
                        }
                    }
                    if let Some(uri_link) = feat.get("uri").and_then(Value::as_str) {
                        if !links.iter().any(|l| l == uri_link) {
                            links.push(uri_link.to_owned());
                        }
                    }
                }
            }
        }
    }

    Some(SocialItem {
        id: uri.to_owned(),
        platform: "bluesky".to_owned(),
        url,
        author: display_name.or_else(|| handle.clone()),
        author_handle: handle.map(|h| format!("@{h}")),
        title: None,
        text,
        created_at,
        tags,
        metrics,
        links,
        media,
        card,
        quote,
        in_reply_to,
    })
}

fn flatten_bsky_thread(
    node: &Value,
    out: &mut Vec<SocialItem>,
    seen: &mut std::collections::HashSet<String>,
) {
    if let Some(parent) = node.get("parent") {
        flatten_bsky_thread(parent, out, seen);
    }
    if let Some(post) = node.get("post") {
        if let Some(item) = parse_bluesky_post_view(post) {
            if item.id.is_empty() || seen.insert(item.id.clone()) {
                out.push(item);
            }
        }
    }
    if let Some(replies) = node.get("replies").and_then(Value::as_array) {
        for reply in replies {
            flatten_bsky_thread(reply, out, seen);
        }
    }
}

async fn run_bluesky(cfg: &SocialConfig, action: &BlueskyAction) -> Result<Value, String> {
    let started = Instant::now();
    let base = resolve_base_url(
        cfg.base_url.as_deref(),
        BLUESKY_BASE_ENV,
        DEFAULT_BLUESKY_BASE,
    );
    let client = build_http_client(cfg.timeout, cfg.direct)?;

    let (mut url, mode, mut meta_extra, profile_url) = match action {
        BlueskyAction::Search { query, limit, sort } => {
            let mut u =
                Url::parse(&format!("{base}/xrpc/app.bsky.feed.searchPosts")).map_err(|e| {
                    typed_error(
                        "invalid_request",
                        format!("Invalid base URL: {e}"),
                        "Check --base-url",
                    )
                })?;
            u.query_pairs_mut()
                .append_pair("q", query)
                .append_pair("limit", &(*limit).clamp(1, 100).to_string())
                .append_pair("sort", sort);
            (u, "search", json!({ "query": query, "sort": sort }), None)
        }
        BlueskyAction::Profile { actor, limit } => {
            let clean_actor = normalize_bluesky_actor(actor);
            let mut u =
                Url::parse(&format!("{base}/xrpc/app.bsky.feed.getAuthorFeed")).map_err(|e| {
                    typed_error(
                        "invalid_request",
                        format!("Invalid base URL: {e}"),
                        "Check --base-url",
                    )
                })?;
            u.query_pairs_mut()
                .append_pair("actor", &clean_actor)
                .append_pair("limit", &(*limit).clamp(1, 100).to_string());
            let mut pu =
                Url::parse(&format!("{base}/xrpc/app.bsky.actor.getProfile")).map_err(|e| {
                    typed_error(
                        "invalid_request",
                        format!("Invalid base URL: {e}"),
                        "Check --base-url",
                    )
                })?;
            pu.query_pairs_mut().append_pair("actor", &clean_actor);
            (u, "profile", json!({ "actor": clean_actor }), Some(pu))
        }
        BlueskyAction::Thread { target, depth } => {
            let uri = normalize_bluesky_post_uri(target)?;
            let mut u =
                Url::parse(&format!("{base}/xrpc/app.bsky.feed.getPostThread")).map_err(|e| {
                    typed_error(
                        "invalid_request",
                        format!("Invalid base URL: {e}"),
                        "Check --base-url",
                    )
                })?;
            u.query_pairs_mut()
                .append_pair("uri", &uri)
                .append_pair("depth", &(*depth).clamp(1, 20).to_string());
            (u, "thread", json!({ "uri": uri, "depth": depth }), None)
        }
    };

    let _ = &mut url;
    let (main_res, profile_res) = if let Some(ref pu) = profile_url {
        let (m, p) = tokio::join!(
            fetch_checked(
                &client,
                url.as_str(),
                "application/json",
                cfg.max_body_bytes
            ),
            fetch_checked(&client, pu.as_str(), "application/json", cfg.max_body_bytes),
        );
        (m, Some(p))
    } else {
        (
            fetch_checked(
                &client,
                url.as_str(),
                "application/json",
                cfg.max_body_bytes,
            )
            .await,
            None,
        )
    };
    let (final_url, body) = main_res?;
    if let Some(Ok((_, prof_body))) = profile_res {
        if let Ok(prof_val) = serde_json::from_str::<Value>(&prof_body) {
            if let Some(obj) = meta_extra.as_object_mut() {
                obj.insert(
                    "profile".to_owned(),
                    json!({
                        "handle": prof_val.get("handle"),
                        "display_name": prof_val.get("displayName"),
                        "description": prof_val.get("description"),
                        "followers": prof_val.get("followersCount"),
                        "following": prof_val.get("followsCount"),
                        "posts": prof_val.get("postsCount"),
                    }),
                );
            }
        }
    }
    let parsed: Value = serde_json::from_str(&body).map_err(|e| {
        typed_error(
            "parse_error",
            format!("Invalid Bluesky JSON response: {e}"),
            "Verify the Bluesky AppView endpoint",
        )
    })?;

    let mut items = Vec::new();
    match action {
        BlueskyAction::Search { .. } => {
            if let Some(posts) = parsed.get("posts").and_then(Value::as_array) {
                for post in posts {
                    if let Some(item) = parse_bluesky_post_view(post) {
                        items.push(item);
                    }
                }
            }
        }
        BlueskyAction::Profile { .. } => {
            if let Some(feed) = parsed.get("feed").and_then(Value::as_array) {
                for entry in feed {
                    if let Some(post) = entry.get("post") {
                        if let Some(item) = parse_bluesky_post_view(post) {
                            items.push(item);
                        }
                    }
                }
            }
        }
        BlueskyAction::Thread { .. } => {
            if let Some(thread) = parsed.get("thread") {
                if let Some(kind) = thread.get("$type").and_then(Value::as_str) {
                    if kind.ends_with("#notFoundPost") {
                        return Err(typed_error(
                            SourceErrorKind::NotFound.as_str(),
                            "Bluesky post was not found (#notFoundPost)",
                            "Verify the post URL or AT-URI exists and is public",
                        ));
                    }
                    if kind.ends_with("#blockedPost") {
                        return Err(typed_error(
                            SourceErrorKind::Blocked.as_str(),
                            "Bluesky post is blocked (#blockedPost)",
                            "The target post or author is blocked from public access",
                        ));
                    }
                }
                let mut seen = std::collections::HashSet::new();
                flatten_bsky_thread(thread, &mut items, &mut seen);
            }
        }
    }

    ensure_non_empty(
        &items,
        cfg.allow_empty,
        "Bluesky",
        "Broaden the query/actor or pass --allow-empty to return exit 0 on empty results",
    )?;

    let freshness = freshest_timestamp(&items);
    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
    Ok(build_payload(
        "social.bluesky",
        "bluesky",
        "bluesky_appview",
        &final_url,
        started.elapsed().as_millis() as u64,
        freshness,
        cfg.wrap_untrusted,
        collisions,
        json!({ "mode": mode, "details": meta_extra }),
        &items,
    ))
}

// ---------------------------------------------------------------------------
// 2. Mastodon / Fediverse Public REST API
// ---------------------------------------------------------------------------

pub fn parse_mastodon_status(status: &Value) -> Option<SocialItem> {
    // Unwrap pure boost/reblog wrapper when outer content is empty
    let raw_html = status.get("content").and_then(Value::as_str).unwrap_or("");
    if raw_html.trim().is_empty() {
        if let Some(reblog) = status.get("reblog").filter(|v| v.is_object()) {
            return parse_mastodon_status(reblog);
        }
    }

    let id = status.get("id").and_then(Value::as_str)?.to_owned();
    let url = status
        .get("url")
        .and_then(Value::as_str)
        .or_else(|| status.get("uri").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let account = status.get("account");
    let acct = account
        .and_then(|a| a.get("acct"))
        .and_then(Value::as_str)
        .map(|s| {
            let trimmed = s.trim_start_matches('@');
            let mut out = String::with_capacity(trimmed.len() + 1);
            out.push('@');
            out.push_str(trimmed);
            out
        });
    let display_name = account
        .and_then(|a| a.get("display_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let text = html_fragment_to_text(raw_html);
    let title = status
        .get("spoiler_text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let created_at = status
        .get("created_at")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let in_reply_to = status
        .get("in_reply_to_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut metrics = BTreeMap::new();
    for (src, dst) in [
        ("favourites_count", "likes"),
        ("reblogs_count", "reposts"),
        ("replies_count", "replies"),
    ] {
        if let Some(v) = status.get(src).and_then(Value::as_u64) {
            metrics.insert(dst.to_owned(), Value::Number(v.into()));
        }
    }

    let tags = status
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            let mut out = Vec::with_capacity(arr.len());
            for t in arr {
                if let Some(name) = t.get("name").and_then(Value::as_str) {
                    out.push(name.to_owned());
                }
            }
            out
        })
        .unwrap_or_default();

    let mut links = Vec::new();
    let mut card = None;
    if let Some(c) = status.get("card").and_then(Value::as_object) {
        let card_url = c
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref u) = card_url {
            links.push(u.clone());
        }
        let card_title = c
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let card_desc = c
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let card_img = c
            .get("image")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if card_title.is_some() || card_desc.is_some() || card_url.is_some() {
            card = Some(SocialCard {
                title: card_title,
                description: card_desc,
                url: card_url,
                image_url: card_img,
            });
        }
    }

    let mut media = Vec::new();
    if let Some(atts) = status.get("media_attachments").and_then(Value::as_array) {
        for att in atts {
            if let Some(u) = att
                .get("url")
                .or_else(|| att.get("preview_url"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                media.push(SocialMediaItem {
                    url: u.to_owned(),
                    kind: att.get("type").and_then(Value::as_str).map(str::to_owned),
                    alt_text: att
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                });
            }
        }
    }

    Some(SocialItem {
        id,
        platform: "mastodon".to_owned(),
        url,
        author: display_name.or_else(|| acct.clone()),
        author_handle: acct,
        title,
        text,
        created_at,
        tags,
        metrics,
        links,
        media,
        card,
        quote: None,
        in_reply_to,
    })
}

fn resolve_mastodon_instance(cfg: &SocialConfig, instance: Option<&str>) -> String {
    if let Some(cli_base) = cfg
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return cli_base.trim_end_matches('/').to_owned();
    }
    if let Some(inst) = instance.map(str::trim).filter(|s| !s.is_empty()) {
        if inst.starts_with("http://") || inst.starts_with("https://") {
            return inst.trim_end_matches('/').to_owned();
        }
        return format!("https://{}", inst.trim_end_matches('/'));
    }
    resolve_base_url(None, MASTODON_BASE_ENV, DEFAULT_MASTODON_BASE)
}

fn parse_mastodon_thread_target(target: &str) -> Result<(Option<String>, String), String> {
    let trimmed = target.trim();
    if let Ok(url) = Url::parse(trimmed) {
        let origin = url.origin().ascii_serialization();
        let id = url
            .path_segments()
            .and_then(|mut s| s.rfind(|seg| !seg.is_empty()))
            .map(str::to_owned)
            .ok_or_else(|| {
                typed_error(
                    "invalid_request",
                    format!("Could not extract status ID from '{target}'"),
                    "Pass a Mastodon status URL like https://mastodon.social/@user/123456 or a numeric ID",
                )
            })?;
        return Ok((Some(origin), id));
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && !trimmed.is_empty()
    {
        return Ok((None, trimmed.to_owned()));
    }
    Err(typed_error(
        "invalid_request",
        format!("Invalid Mastodon status target '{target}'"),
        "Pass a Mastodon status URL or status ID",
    ))
}

async fn run_mastodon(cfg: &SocialConfig, action: &MastodonAction) -> Result<Value, String> {
    let started = Instant::now();
    let client = build_http_client(cfg.timeout, cfg.direct)?;

    match action {
        MastodonAction::Tag {
            tag,
            instance,
            limit,
        } => {
            let base = resolve_mastodon_instance(cfg, instance.as_deref());
            let clean_tag = tag.trim().trim_start_matches('#');
            let mut url =
                Url::parse(&format!("{base}/api/v1/timelines/tag/{clean_tag}")).map_err(|e| {
                    typed_error(
                        "invalid_request",
                        format!("Invalid Mastodon URL: {e}"),
                        "Check --instance or tag",
                    )
                })?;
            url.query_pairs_mut()
                .append_pair("limit", &(*limit).clamp(1, 40).to_string());
            let (final_url, body) = fetch_checked(
                &client,
                url.as_str(),
                "application/json",
                cfg.max_body_bytes,
            )
            .await?;
            let arr: Vec<Value> = serde_json::from_str(&body).map_err(|e| {
                typed_error(
                    "parse_error",
                    format!("Invalid Mastodon JSON: {e}"),
                    "Check instance API",
                )
            })?;
            let mut items: Vec<SocialItem> = arr.iter().filter_map(parse_mastodon_status).collect();
            ensure_non_empty(
                &items,
                cfg.allow_empty,
                "Mastodon tag timeline",
                "Try another hashtag/instance or pass --allow-empty to return exit 0",
            )?;

            let freshness = freshest_timestamp(&items);
            let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
            Ok(build_payload(
                "social.mastodon",
                "mastodon",
                "mastodon_api",
                &final_url,
                started.elapsed().as_millis() as u64,
                freshness,
                cfg.wrap_untrusted,
                collisions,
                json!({ "mode": "tag", "tag": clean_tag, "instance": base }),
                &items,
            ))
        }
        MastodonAction::Timeline {
            instance,
            local,
            limit,
        } => {
            let base = resolve_mastodon_instance(cfg, instance.as_deref());
            let mut url = Url::parse(&format!("{base}/api/v1/timelines/public")).map_err(|e| {
                typed_error(
                    "invalid_request",
                    format!("Invalid Mastodon URL: {e}"),
                    "Check --instance",
                )
            })?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("limit", &(*limit).clamp(1, 40).to_string());
                if *local {
                    pairs.append_pair("local", "true");
                }
            }
            let (final_url, body) = fetch_checked(
                &client,
                url.as_str(),
                "application/json",
                cfg.max_body_bytes,
            )
            .await?;
            let arr: Vec<Value> = serde_json::from_str(&body).map_err(|e| {
                typed_error(
                    "parse_error",
                    format!("Invalid Mastodon JSON: {e}"),
                    "Check instance API",
                )
            })?;
            let mut items: Vec<SocialItem> = arr.iter().filter_map(parse_mastodon_status).collect();
            ensure_non_empty(
                &items,
                cfg.allow_empty,
                "Mastodon public timeline",
                "Try another --instance or pass --allow-empty to return exit 0",
            )?;

            let freshness = freshest_timestamp(&items);
            let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
            Ok(build_payload(
                "social.mastodon",
                "mastodon",
                "mastodon_api",
                &final_url,
                started.elapsed().as_millis() as u64,
                freshness,
                cfg.wrap_untrusted,
                collisions,
                json!({ "mode": "timeline", "local": local, "instance": base }),
                &items,
            ))
        }
        MastodonAction::Search {
            query,
            instance,
            limit,
        } => {
            let base = resolve_mastodon_instance(cfg, instance.as_deref());
            let mut url = Url::parse(&format!("{base}/api/v2/search")).map_err(|e| {
                typed_error(
                    "invalid_request",
                    format!("Invalid Mastodon URL: {e}"),
                    "Check --instance",
                )
            })?;
            url.query_pairs_mut()
                .append_pair("q", query)
                .append_pair("type", "statuses")
                .append_pair("limit", &(*limit).clamp(1, 40).to_string());
            let (final_url, body) = fetch_checked(
                &client,
                url.as_str(),
                "application/json",
                cfg.max_body_bytes,
            )
            .await?;
            let parsed: Value = serde_json::from_str(&body).map_err(|e| {
                typed_error(
                    "parse_error",
                    format!("Invalid Mastodon search JSON: {e}"),
                    "Check instance API",
                )
            })?;
            let mut items: Vec<SocialItem> = parsed
                .get("statuses")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(parse_mastodon_status).collect())
                .unwrap_or_default();
            ensure_non_empty(
                &items,
                cfg.allow_empty,
                "Mastodon search",
                "Many Mastodon instances require authentication for /api/v2/search (returning empty anonymously); try `rscr social mastodon tag <TAG>`, another --instance, or pass --allow-empty",
            )?;

            let freshness = freshest_timestamp(&items);
            let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
            Ok(build_payload(
                "social.mastodon",
                "mastodon",
                "mastodon_api",
                &final_url,
                started.elapsed().as_millis() as u64,
                freshness,
                cfg.wrap_untrusted,
                collisions,
                json!({ "mode": "search", "query": query, "instance": base }),
                &items,
            ))
        }
        MastodonAction::Thread { target, instance } => {
            let (inferred_origin, status_id) = parse_mastodon_thread_target(target)?;
            let base = if cfg.base_url.is_some() || instance.is_some() {
                resolve_mastodon_instance(cfg, instance.as_deref())
            } else if let Some(origin) = inferred_origin {
                origin
            } else {
                resolve_mastodon_instance(cfg, None)
            };
            let status_url = format!("{base}/api/v1/statuses/{status_id}");
            let context_url = format!("{base}/api/v1/statuses/{status_id}/context");

            // Fetch status + conversation context in parallel for sub-second thread retrieval.
            let (status_res, ctx_res) = tokio::join!(
                fetch_checked(&client, &status_url, "application/json", cfg.max_body_bytes),
                fetch_checked(
                    &client,
                    &context_url,
                    "application/json",
                    cfg.max_body_bytes
                ),
            );

            match status_res {
                Ok((final_url, status_body)) => {
                    let root_val: Value = serde_json::from_str(&status_body).map_err(|e| {
                        typed_error(
                            "parse_error",
                            format!("Invalid Mastodon status JSON: {e}"),
                            "Check status ID",
                        )
                    })?;

                    let mut items = Vec::new();
                    if let Ok((_, ctx_body)) = ctx_res {
                        if let Ok(ctx_val) = serde_json::from_str::<Value>(&ctx_body) {
                            if let Some(ancestors) =
                                ctx_val.get("ancestors").and_then(Value::as_array)
                            {
                                for st in ancestors {
                                    if let Some(item) = parse_mastodon_status(st) {
                                        items.push(item);
                                    }
                                }
                            }
                            if let Some(root_item) = parse_mastodon_status(&root_val) {
                                items.push(root_item);
                            }
                            if let Some(descendants) =
                                ctx_val.get("descendants").and_then(Value::as_array)
                            {
                                for st in descendants {
                                    if let Some(item) = parse_mastodon_status(st) {
                                        items.push(item);
                                    }
                                }
                            }
                        } else if let Some(root_item) = parse_mastodon_status(&root_val) {
                            items.push(root_item);
                        }
                    } else if let Some(root_item) = parse_mastodon_status(&root_val) {
                        items.push(root_item);
                    }

                    ensure_non_empty(
                        &items,
                        cfg.allow_empty,
                        "Mastodon thread",
                        "Verify the status ID/URL or pass --allow-empty to return exit 0",
                    )?;

                    let freshness = freshest_timestamp(&items);
                    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                    Ok(build_payload(
                        "social.mastodon",
                        "mastodon",
                        "mastodon_api",
                        &final_url,
                        started.elapsed().as_millis() as u64,
                        freshness,
                        cfg.wrap_untrusted,
                        collisions,
                        json!({ "mode": "thread", "status_id": status_id, "instance": base }),
                        &items,
                    ))
                }
                Err(api_err) => {
                    // Automatic HTML fallback when target is an HTTP(S) URL and the Fediverse
                    // instance disables unauthenticated `/api/v1/statuses/<id>`.
                    if target.starts_with("http://") || target.starts_with("https://") {
                        if let Ok((html_url, html)) = fetch_checked(
                            &client,
                            target,
                            "text/html,application/xhtml+xml",
                            cfg.max_body_bytes,
                        )
                        .await
                        {
                            if let Some((item, src)) =
                                parse_structured_social_html(&html, &html_url, "mastodon")
                            {
                                let mut items = vec![item];
                                let freshness = freshest_timestamp(&items);
                                let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                                return Ok(build_payload(
                                    "social.mastodon",
                                    "mastodon",
                                    "mastodon_html_fallback",
                                    &html_url,
                                    started.elapsed().as_millis() as u64,
                                    freshness,
                                    cfg.wrap_untrusted,
                                    collisions,
                                    json!({
                                        "mode": "thread",
                                        "status_id": status_id,
                                        "instance": base,
                                        "extraction_source": src,
                                    }),
                                    &items,
                                ));
                            }
                        }
                    }
                    Err(api_err)
                }
            }
        }
        MastodonAction::Profile {
            actor,
            instance,
            limit,
        } => {
            let trimmed = actor.trim();
            let (inferred_origin, acct) = if let Ok(u) = Url::parse(trimmed) {
                let origin = u.origin().ascii_serialization();
                let seg = u
                    .path_segments()
                    .and_then(|mut s| s.find(|p| !p.is_empty()))
                    .unwrap_or("")
                    .trim_start_matches('@')
                    .to_owned();
                (Some(origin), seg)
            } else {
                let clean = trimmed.trim_start_matches('@');
                if let Some((user, host)) = clean.split_once('@') {
                    (Some(format!("https://{host}")), user.to_owned())
                } else {
                    (None, clean.to_owned())
                }
            };
            if acct.is_empty() {
                return Err(typed_error(
                    "invalid_request",
                    format!("Could not parse Mastodon actor '{actor}'"),
                    "Pass @user, user@instance.tld, or https://instance/@user",
                ));
            }
            let base = if cfg.base_url.is_some() || instance.is_some() {
                resolve_mastodon_instance(cfg, instance.as_deref())
            } else if let Some(origin) = inferred_origin {
                origin
            } else {
                resolve_mastodon_instance(cfg, None)
            };

            let mut lookup_url =
                Url::parse(&format!("{base}/api/v1/accounts/lookup")).map_err(|e| {
                    typed_error(
                        "invalid_request",
                        format!("Invalid Mastodon URL: {e}"),
                        "Check --instance",
                    )
                })?;
            lookup_url.query_pairs_mut().append_pair("acct", &acct);

            match fetch_checked(
                &client,
                lookup_url.as_str(),
                "application/json",
                cfg.max_body_bytes,
            )
            .await
            {
                Ok((_, acct_body)) => {
                    let acct_val: Value = serde_json::from_str(&acct_body).map_err(|e| {
                        typed_error(
                            "parse_error",
                            format!("Invalid Mastodon account JSON: {e}"),
                            "Check instance API",
                        )
                    })?;
                    let account_id =
                        acct_val.get("id").and_then(Value::as_str).ok_or_else(|| {
                            typed_error(
                                "not_found",
                                format!("Mastodon account '{acct}' not found"),
                                "Verify handle and --instance",
                            )
                        })?;
                    let mut statuses_url =
                        Url::parse(&format!("{base}/api/v1/accounts/{account_id}/statuses"))
                            .map_err(|e| {
                                typed_error(
                                    "invalid_request",
                                    format!("Invalid Mastodon URL: {e}"),
                                    "Check --instance",
                                )
                            })?;
                    statuses_url
                        .query_pairs_mut()
                        .append_pair("limit", &(*limit).clamp(1, 40).to_string());
                    let (final_url, st_body) = fetch_checked(
                        &client,
                        statuses_url.as_str(),
                        "application/json",
                        cfg.max_body_bytes,
                    )
                    .await?;
                    let arr: Vec<Value> = serde_json::from_str(&st_body).map_err(|e| {
                        typed_error(
                            "parse_error",
                            format!("Invalid Mastodon statuses JSON: {e}"),
                            "Check instance API",
                        )
                    })?;
                    let mut items: Vec<SocialItem> =
                        arr.iter().filter_map(parse_mastodon_status).collect();
                    ensure_non_empty(
                        &items,
                        cfg.allow_empty,
                        "Mastodon profile",
                        "Verify the account has public statuses or pass --allow-empty",
                    )?;
                    let freshness = freshest_timestamp(&items);
                    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                    let profile_meta = json!({
                        "id": account_id,
                        "acct": acct_val.get("acct"),
                        "display_name": acct_val.get("display_name"),
                        "followers": acct_val.get("followers_count"),
                        "following": acct_val.get("following_count"),
                        "statuses": acct_val.get("statuses_count"),
                    });
                    Ok(build_payload(
                        "social.mastodon",
                        "mastodon",
                        "mastodon_api",
                        &final_url,
                        started.elapsed().as_millis() as u64,
                        freshness,
                        cfg.wrap_untrusted,
                        collisions,
                        json!({
                            "mode": "profile",
                            "acct": acct,
                            "instance": base,
                            "profile": profile_meta,
                        }),
                        &items,
                    ))
                }
                Err(api_err) => {
                    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                        if let Ok((html_url, html)) = fetch_checked(
                            &client,
                            trimmed,
                            "text/html,application/xhtml+xml",
                            cfg.max_body_bytes,
                        )
                        .await
                        {
                            if let Some((item, src)) =
                                parse_structured_social_html(&html, &html_url, "mastodon")
                            {
                                let mut items = vec![item];
                                let freshness = freshest_timestamp(&items);
                                let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                                return Ok(build_payload(
                                    "social.mastodon",
                                    "mastodon",
                                    "mastodon_html_fallback",
                                    &html_url,
                                    started.elapsed().as_millis() as u64,
                                    freshness,
                                    cfg.wrap_untrusted,
                                    collisions,
                                    json!({
                                        "mode": "profile",
                                        "acct": acct,
                                        "instance": base,
                                        "extraction_source": src,
                                    }),
                                    &items,
                                ));
                            }
                        }
                    }
                    Err(api_err)
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Telegram Public Channel (`t.me/s/<channel>`)
// ---------------------------------------------------------------------------

pub fn normalize_telegram_channel(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let candidate = if let Ok(url) = Url::parse(trimmed) {
        let segs: Vec<String> = url
            .path_segments()
            .map(|s| s.filter(|p| !p.is_empty()).map(str::to_owned).collect())
            .unwrap_or_default();
        if segs.first().map(String::as_str) == Some("s") {
            segs.get(1).cloned().unwrap_or_default()
        } else {
            segs.first().cloned().unwrap_or_default()
        }
    } else {
        trimmed
            .trim_start_matches('@')
            .trim_start_matches("t.me/s/")
            .trim_start_matches("t.me/")
            .trim_end_matches('/')
            .to_owned()
    };
    let clean = candidate.trim_start_matches('@');
    if clean.is_empty() || !clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(typed_error(
            "invalid_request",
            format!("Invalid Telegram public channel '{raw}'"),
            "Pass a channel handle like `durov`, `@durov`, or `https://t.me/s/durov`",
        ));
    }
    Ok(clean.to_owned())
}

#[inline]
fn has_css_class(class_attr: &str, target: &str) -> bool {
    class_attr.split_ascii_whitespace().any(|c| c == target)
}

/// Find the byte index of the matching closing `</tag_name>` starting at `content_start`
/// (with initial nesting depth 1), returning `(inner_end, after_close_tag)`.
fn find_matching_html_end(html: &str, tag_name: &str, content_start: usize) -> (usize, usize) {
    let bytes = html.as_bytes();
    let tlen = tag_name.len();
    let mut depth = 1usize;
    let mut pos = content_start;

    while let Some(rel) = html[pos..].find('<') {
        let lt = pos + rel;
        let rest = &html[lt..];
        if let Some(after_comment) = rest.strip_prefix("<!--") {
            if let Some(end_rel) = after_comment.find("-->") {
                pos = lt + 4 + end_rel + 3;
                continue;
            }
            return (html.len(), html.len());
        }
        let Some(gt) = find_tag_close(html, lt + 1) else {
            return (html.len(), html.len());
        };
        let inside = &html[lt + 1..gt];
        let trimmed = inside.trim_start();
        let is_close = trimmed.starts_with('/');
        let name_part = if is_close {
            trimmed[1..].trim_start()
        } else {
            trimmed
        };
        if name_part.len() >= tlen
            && name_part.as_bytes()[..tlen].eq_ignore_ascii_case(tag_name.as_bytes())
            && (name_part.len() == tlen
                || matches!(
                    name_part.as_bytes()[tlen],
                    b' ' | b'\t' | b'\n' | b'\r' | b'/'
                ))
        {
            if is_close {
                depth -= 1;
                if depth == 0 {
                    return (lt, gt + 1);
                }
            } else if bytes[gt - 1] != b'/' {
                depth += 1;
            }
        }
        pos = gt + 1;
    }
    (html.len(), html.len())
}

pub fn parse_telegram_channel_html(html: &str, channel: &str, limit: usize) -> Vec<SocialItem> {
    if limit == 0 || !html.contains("tgme_widget_message") {
        return Vec::new();
    }

    // Pass 1: locate all `.tgme_widget_message` element spans without building a DOM.
    let mut msg_spans: Vec<(&str, &str)> = Vec::new();
    let bytes = html.as_bytes();
    let mut scan = 0usize;
    while let Some(rel) = html[scan..].find("tgme_widget_message") {
        let hit = scan + rel;
        let after_hit = hit + "tgme_widget_message".len();
        let before_ok =
            hit > 0 && matches!(bytes[hit - 1], b'"' | b'\'' | b' ' | b'\t' | b'\n' | b'\r');
        let after_ok = after_hit < bytes.len()
            && matches!(
                bytes[after_hit],
                b'"' | b'\'' | b' ' | b'\t' | b'\n' | b'\r'
            );
        if !before_ok || !after_ok {
            scan = after_hit;
            continue;
        }
        let Some(lt) = html[..hit].rfind('<') else {
            scan = after_hit;
            continue;
        };
        let Some(gt) = find_tag_close(html, lt + 1) else {
            break;
        };
        if gt < hit {
            scan = after_hit;
            continue;
        }
        let open_inside = &html[lt + 1..gt];
        let trimmed = open_inside.trim_start();
        if trimmed.starts_with('/') || trimmed.starts_with('!') {
            scan = gt + 1;
            continue;
        }
        let name_end = trimmed
            .as_bytes()
            .iter()
            .position(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'/'))
            .unwrap_or(trimmed.len());
        let tag_name = &trimmed[..name_end];
        let attrs = &trimmed[name_end..];
        if !extract_xml_attr_raw(attrs, "class")
            .is_some_and(|c| has_css_class(c, "tgme_widget_message"))
        {
            scan = gt + 1;
            continue;
        }
        let content_start = gt + 1;
        let (inner_end, after_close) = if bytes[gt - 1] == b'/' {
            (content_start, content_start)
        } else {
            find_matching_html_end(html, tag_name, content_start)
        };
        msg_spans.push((attrs, &html[content_start..inner_end]));
        scan = after_close;
    }

    if msg_spans.is_empty() {
        return Vec::new();
    }

    // Telegram renders oldest->newest in DOM; iterate newest->oldest and stop at `limit`.
    let author_handle = format!("@{channel}");
    let mut items = Vec::with_capacity(limit.min(msg_spans.len()));

    for (idx, (msg_attrs, inner)) in msg_spans.iter().enumerate().rev() {
        if items.len() >= limit {
            break;
        }
        let data_post = extract_xml_attr_raw(msg_attrs, "data-post")
            .map(decode_xml_entities)
            .unwrap_or_default();

        let mut post_url: Option<String> = None;
        let mut author: Option<String> = None;
        let mut text: Option<String> = None;
        let mut created_at: Option<String> = None;
        let mut views: Option<String> = None;
        let mut links: Vec<String> = Vec::new();

        let inner_bytes = inner.as_bytes();
        let mut pos = 0usize;
        while let Some(rel) = inner[pos..].find('<') {
            let lt = pos + rel;
            let rest = &inner[lt..];
            if let Some(after_comment) = rest.strip_prefix("<!--") {
                if let Some(end_rel) = after_comment.find("-->") {
                    pos = lt + 4 + end_rel + 3;
                    continue;
                }
                break;
            }
            let Some(gt) = find_tag_close(inner, lt + 1) else {
                break;
            };
            let inside = &inner[lt + 1..gt];
            let trimmed = inside.trim_start();
            if trimmed.starts_with('/') || trimmed.starts_with('!') {
                pos = gt + 1;
                continue;
            }
            let name_end = trimmed
                .as_bytes()
                .iter()
                .position(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'/'))
                .unwrap_or(trimmed.len());
            let tag_name = &trimmed[..name_end];
            let attrs = &trimmed[name_end..];
            let self_closing = inner_bytes[gt - 1] == b'/';

            if created_at.is_none() && tag_name.eq_ignore_ascii_case("time") {
                if let Some(dt) = extract_xml_attr_raw(attrs, "datetime") {
                    created_at = Some(decode_xml_entities(dt));
                }
                pos = gt + 1;
                continue;
            }

            if let Some(class_val) = extract_xml_attr_raw(attrs, "class") {
                if post_url.is_none()
                    && tag_name.eq_ignore_ascii_case("a")
                    && has_css_class(class_val, "tgme_widget_message_date")
                {
                    if let Some(href) = extract_xml_attr_raw(attrs, "href") {
                        post_url = Some(decode_xml_entities(href));
                    }
                    pos = gt + 1;
                    continue;
                }
                if author.is_none()
                    && !self_closing
                    && has_css_class(class_val, "tgme_widget_message_owner_name")
                {
                    let (end_pos, after_close) = find_matching_html_end(inner, tag_name, gt + 1);
                    let extracted = html_fragment_to_text_impl(&inner[gt + 1..end_pos], None);
                    if !extracted.is_empty() {
                        author = Some(extracted);
                    }
                    pos = after_close;
                    continue;
                }
                if text.is_none()
                    && !self_closing
                    && has_css_class(class_val, "tgme_widget_message_text")
                {
                    let (end_pos, after_close) = find_matching_html_end(inner, tag_name, gt + 1);
                    let extracted =
                        html_fragment_to_text_impl(&inner[gt + 1..end_pos], Some(&mut links));
                    text = Some(extracted);
                    pos = after_close;
                    continue;
                }
                if views.is_none()
                    && !self_closing
                    && has_css_class(class_val, "tgme_widget_message_views")
                {
                    let (end_pos, after_close) = find_matching_html_end(inner, tag_name, gt + 1);
                    let extracted = html_fragment_to_text_impl(&inner[gt + 1..end_pos], None);
                    if !extracted.is_empty() {
                        views = Some(extracted);
                    }
                    pos = after_close;
                    continue;
                }
            }
            pos = gt + 1;
        }

        let text = text.unwrap_or_default();
        if text.is_empty() && data_post.is_empty() {
            continue;
        }

        let post_url = post_url.unwrap_or_else(|| {
            if !data_post.is_empty() {
                format!("https://t.me/{data_post}")
            } else {
                format!("https://t.me/s/{channel}")
            }
        });

        let mut metrics = BTreeMap::new();
        if let Some(v) = views {
            metrics.insert("views".to_owned(), Value::String(v));
        }

        items.push(SocialItem {
            id: if data_post.is_empty() {
                format!("{channel}/{}", idx + 1)
            } else {
                data_post
            },
            platform: "telegram".to_owned(),
            url: post_url,
            author,
            author_handle: Some(author_handle.clone()),
            title: None,
            text,
            created_at,
            tags: Vec::new(),
            metrics,
            links,
            ..Default::default()
        });
    }

    items
}

async fn run_telegram(
    cfg: &SocialConfig,
    channel: &str,
    limit: usize,
    before: Option<u64>,
) -> Result<Value, String> {
    let started = Instant::now();
    let clean_channel = normalize_telegram_channel(channel)?;
    let base = resolve_base_url(
        cfg.base_url.as_deref(),
        TELEGRAM_BASE_ENV,
        DEFAULT_TELEGRAM_BASE,
    );
    let mut url = Url::parse(&format!("{base}/s/{clean_channel}")).map_err(|e| {
        typed_error(
            "invalid_request",
            format!("Invalid Telegram URL: {e}"),
            "Check --base-url",
        )
    })?;
    if let Some(before_id) = before {
        url.query_pairs_mut()
            .append_pair("before", &before_id.to_string());
    }

    let client = build_http_client(cfg.timeout, cfg.direct)?;
    let (final_url, html) = fetch_checked(
        &client,
        url.as_str(),
        "text/html,application/xhtml+xml",
        cfg.max_body_bytes,
    )
    .await?;

    let mut items = parse_telegram_channel_html(&html, &clean_channel, limit);
    ensure_non_empty(
        &items,
        cfg.allow_empty,
        "Telegram channel",
        "Verify the channel is public and has posts, or pass --allow-empty to return exit 0",
    )?;
    let freshness = freshest_timestamp(&items);
    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
    Ok(build_payload(
        "social.telegram",
        "telegram",
        "telegram_web_preview",
        &final_url,
        started.elapsed().as_millis() as u64,
        freshness,
        cfg.wrap_untrusted,
        collisions,
        json!({ "channel": clean_channel, "before": before }),
        &items,
    ))
}

// ---------------------------------------------------------------------------
// 4. Hatena Bookmark (Collective-Intelligence Entry JSONLite API)
// ---------------------------------------------------------------------------

pub struct HatenaEntrySummary {
    pub entry_title: Option<String>,
    pub entry_url: String,
    pub eid: Option<String>,
    pub bookmark_count: u64,
    pub comment_count: usize,
    pub items: Vec<SocialItem>,
}

pub fn parse_hatena_jsonlite(
    body: &str,
    target_url: &str,
    limit: usize,
    comments_only: bool,
) -> Result<HatenaEntrySummary, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(HatenaEntrySummary {
            entry_title: None,
            entry_url: target_url.to_owned(),
            eid: None,
            bookmark_count: 0,
            comment_count: 0,
            items: Vec::new(),
        });
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|e| {
        typed_error(
            "parse_error",
            format!("Invalid Hatena Bookmark JSONLite response: {e}"),
            "Verify the Hatena endpoint or --base-url",
        )
    })?;
    if val.is_null() {
        return Ok(HatenaEntrySummary {
            entry_title: None,
            entry_url: target_url.to_owned(),
            eid: None,
            bookmark_count: 0,
            comment_count: 0,
            items: Vec::new(),
        });
    }

    let entry_title = val.get("title").and_then(Value::as_str).map(str::to_owned);
    let entry_url = val
        .get("entry_url")
        .and_then(Value::as_str)
        .or_else(|| val.get("url").and_then(Value::as_str))
        .unwrap_or(target_url)
        .to_owned();
    let eid = val.get("eid").and_then(|v| {
        v.as_str()
            .map(str::to_owned)
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    });
    let bookmark_count = val.get("count").and_then(Value::as_u64).unwrap_or(0);

    let bookmarks = val
        .get("bookmarks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut total_comments = 0usize;
    let mut items = Vec::with_capacity(limit.min(bookmarks.len()));
    let eid_prefix = eid.as_deref().unwrap_or("entry");
    for bm in bookmarks {
        let comment_str = bm
            .get("comment")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !comment_str.is_empty() {
            total_comments += 1;
        } else if comments_only {
            continue;
        }
        if items.len() >= limit {
            continue;
        }
        let user_str = bm
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("anonymous");
        let timestamp = bm
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let tags: Vec<String> = bm
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| {
                let mut out = Vec::with_capacity(arr.len());
                for t in arr {
                    if let Some(s) = t.as_str() {
                        out.push(s.to_owned());
                    }
                }
                out
            })
            .unwrap_or_default();

        let item_url = if let Some(ref e) = eid {
            format!("https://b.hatena.ne.jp/entry/{e}/comment/{user_str}")
        } else {
            entry_url.clone()
        };

        items.push(SocialItem {
            id: format!("{eid_prefix}:{user_str}"),
            platform: "hatena".to_owned(),
            url: item_url,
            author: Some(user_str.to_owned()),
            author_handle: Some(format!("id:{user_str}")),
            title: None,
            text: comment_str.to_owned(),
            created_at: timestamp,
            tags,
            metrics: BTreeMap::new(),
            links: Vec::new(),
            ..Default::default()
        });
    }
    Ok(HatenaEntrySummary {
        entry_title,
        entry_url,
        eid,
        bookmark_count,
        comment_count: total_comments,
        items,
    })
}

async fn run_hatena(
    cfg: &SocialConfig,
    target_url: &str,
    limit: usize,
    comments_only: bool,
) -> Result<Value, String> {
    let started = Instant::now();
    let base = resolve_base_url(
        cfg.base_url.as_deref(),
        HATENA_BASE_ENV,
        DEFAULT_HATENA_BASE,
    );
    let mut url = Url::parse(&format!("{base}/entry/jsonlite/")).map_err(|e| {
        typed_error(
            "invalid_request",
            format!("Invalid Hatena base URL: {e}"),
            "Check --base-url",
        )
    })?;
    url.query_pairs_mut().append_pair("url", target_url);

    let client = build_http_client(cfg.timeout, cfg.direct)?;
    let (final_url, body) = fetch_checked(
        &client,
        url.as_str(),
        "application/json",
        cfg.max_body_bytes,
    )
    .await?;

    let mut summary = parse_hatena_jsonlite(&body, target_url, limit, comments_only)?;
    ensure_non_empty(
        &summary.items,
        cfg.allow_empty,
        "Hatena Bookmark",
        "No matching bookmarks/comments found for URL; try without --comments-only or pass --allow-empty",
    )?;
    let freshness = freshest_timestamp(&summary.items);
    let mut collisions = sanitize_items(&mut summary.items, cfg.wrap_untrusted);
    let clean_entry_title = summary.entry_title.map(|t| {
        let (wrapped, c) = sanitize_and_wrap_untrusted(&t, &summary.entry_url, cfg.wrap_untrusted);
        collisions += c;
        wrapped
    });

    Ok(build_payload(
        "social.hatena",
        "hatena",
        "hatena_jsonlite",
        &final_url,
        started.elapsed().as_millis() as u64,
        freshness,
        cfg.wrap_untrusted,
        collisions,
        json!({
            "target_url": target_url,
            "entry_title": clean_entry_title,
            "entry_url": summary.entry_url,
            "eid": summary.eid,
            "bookmark_count": summary.bookmark_count,
            "comment_count": summary.comment_count,
            "comments_only": comments_only,
        }),
        &summary.items,
    ))
}

// ---------------------------------------------------------------------------
// 5. Structured HTML Extraction (JSON-LD / __NEXT_DATA__ / OGP) &
//    Zenn / note / Qiita / Substack / Threads Hardened Adapters
// ---------------------------------------------------------------------------

pub fn parse_structured_social_html(
    html: &str,
    url: &str,
    platform: &str,
) -> Option<(SocialItem, String)> {
    let extracted = extract_structured_page_post(html, url, platform)?;
    let media = extracted
        .media_urls
        .into_iter()
        .map(|u| SocialMediaItem {
            url: u,
            kind: Some("image".to_owned()),
            alt_text: None,
        })
        .collect();
    let item = SocialItem {
        id: url.to_owned(),
        platform: platform.to_owned(),
        url: url.to_owned(),
        author: extracted.author,
        author_handle: extracted.author_handle,
        title: extracted.title,
        text: extracted.text,
        created_at: extracted.created_at,
        tags: extracted.tags,
        metrics: extracted.metrics,
        links: extracted.links,
        media,
        card: None,
        quote: None,
        in_reply_to: None,
    };
    Some((item, extracted.extraction_source))
}

fn extract_zenn_article_slug(raw: &str) -> Option<String> {
    let u = Url::parse(raw).ok()?;
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    // /<user>/articles/<slug>
    for pair in segs.windows(2) {
        if pair[0] == "articles" && !pair[1].is_empty() {
            return Some(pair[1].to_owned());
        }
    }
    None
}

fn extract_note_article_key(raw: &str) -> Option<String> {
    let u = Url::parse(raw).ok()?;
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    // /<user>/n/<note_key>
    for pair in segs.windows(2) {
        if pair[0] == "n" && !pair[1].is_empty() {
            return Some(pair[1].to_owned());
        }
    }
    None
}

fn extract_qiita_item_id(raw: &str) -> Option<String> {
    let u = Url::parse(raw).ok()?;
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    // /<user>/items/<item_id>
    for pair in segs.windows(2) {
        if pair[0] == "items" && !pair[1].is_empty() {
            return Some(pair[1].to_owned());
        }
    }
    None
}

fn parse_zenn_article_api_json(val: &Value, fallback_url: &str) -> Option<SocialItem> {
    let art = val.get("article").unwrap_or(val);
    let slug = art
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let title = art
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let raw_body = art
        .get("body_html")
        .or_else(|| art.get("body"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = if raw_body.contains('<') && raw_body.contains('>') {
        html_fragment_to_text(raw_body)
    } else {
        raw_body.trim().to_owned()
    };
    if text.is_empty() && title.is_none() {
        return None;
    }
    let user = art.get("user");
    let author = user
        .and_then(|u| u.get("name").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let username = user
        .and_then(|u| u.get("username").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let path = art.get("path").and_then(Value::as_str);
    let url = path
        .map(|p| format!("https://zenn.dev{p}"))
        .unwrap_or_else(|| fallback_url.to_owned());
    let created_at = art
        .get("published_at")
        .or_else(|| art.get("created_at"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let tags = art
        .get("topics")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.get("display_name")
                        .or_else(|| t.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut metrics = BTreeMap::new();
    for (src, dst) in [
        ("liked_count", "likes"),
        ("bookmarked_count", "bookmarks"),
        ("comments_count", "replies"),
    ] {
        if let Some(v) = art.get(src).and_then(Value::as_u64) {
            metrics.insert(dst.to_owned(), json!(v));
        }
    }
    Some(SocialItem {
        id: if slug.is_empty() { url.clone() } else { slug },
        platform: "zenn".to_owned(),
        url,
        author: author.or_else(|| username.clone()),
        author_handle: username.map(|u| format!("@{u}")),
        title,
        text,
        created_at,
        tags,
        metrics,
        ..Default::default()
    })
}

fn parse_note_api_v3_json(val: &Value, fallback_url: &str) -> Option<SocialItem> {
    let data = val.get("data").unwrap_or(val);
    let key = data
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let title = data
        .get("name")
        .or_else(|| data.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let raw_body = data
        .get("body")
        .or_else(|| data.get("free_body"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = if raw_body.contains('<') && raw_body.contains('>') {
        html_fragment_to_text(raw_body)
    } else {
        raw_body.trim().to_owned()
    };
    if text.is_empty() && title.is_none() {
        return None;
    }
    let user = data.get("user");
    let author = user
        .and_then(|u| {
            u.get("nickname")
                .or_else(|| u.get("name"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let urlname = user
        .and_then(|u| u.get("urlname").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let url = data
        .get("note_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| fallback_url.to_owned());
    let created_at = data
        .get("publish_at")
        .or_else(|| data.get("publishAt"))
        .or_else(|| data.get("created_at"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let tags = data
        .get("hashtag_notes")
        .or_else(|| data.get("hashtags"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|h| {
                    h.as_str()
                        .or_else(|| {
                            h.get("hashtag")
                                .and_then(|inner| inner.get("name"))
                                .and_then(Value::as_str)
                        })
                        .or_else(|| h.get("name").and_then(Value::as_str))
                        .map(|s| s.trim_start_matches('#').to_owned())
                })
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut metrics = BTreeMap::new();
    for (src, dst) in [
        ("like_count", "likes"),
        ("likeCount", "likes"),
        ("comment_count", "replies"),
        ("commentCount", "replies"),
    ] {
        if let Some(v) = data.get(src).and_then(Value::as_u64) {
            metrics.insert(dst.to_owned(), json!(v));
        }
    }
    Some(SocialItem {
        id: if key.is_empty() { url.clone() } else { key },
        platform: "note".to_owned(),
        url,
        author: author.or_else(|| urlname.clone()),
        author_handle: urlname.map(|u| format!("@{u}")),
        title,
        text,
        created_at,
        tags,
        metrics,
        ..Default::default()
    })
}

async fn run_zenn(
    cfg: &SocialConfig,
    target: Option<&str>,
    topic: Option<&str>,
    user: Option<&str>,
    limit: usize,
) -> Result<Value, String> {
    let started = Instant::now();
    let base = resolve_base_url(cfg.base_url.as_deref(), ZENN_BASE_ENV, DEFAULT_ZENN_BASE);
    let client = build_http_client(cfg.timeout, cfg.direct)?;

    // Fast-path: single Zenn article URL -> `/api/articles/<slug>` with HTML structured fallback.
    if topic.is_none() && user.is_none() {
        if let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(slug) = extract_zenn_article_slug(raw) {
                let api_url = format!("{base}/api/articles/{slug}");
                if let Ok((final_url, body)) =
                    fetch_checked(&client, &api_url, "application/json", cfg.max_body_bytes).await
                {
                    if let Ok(val) = serde_json::from_str::<Value>(&body) {
                        if let Some(item) = parse_zenn_article_api_json(&val, raw) {
                            let mut items = vec![item];
                            let freshness = freshest_timestamp(&items);
                            let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                            return Ok(build_payload(
                                "social.zenn",
                                "zenn",
                                "zenn_api",
                                &final_url,
                                started.elapsed().as_millis() as u64,
                                freshness,
                                cfg.wrap_untrusted,
                                collisions,
                                json!({ "mode": "article", "slug": slug, "target": raw }),
                                &items,
                            ));
                        }
                    }
                }
                // Fallback to structured HTML (__NEXT_DATA__ / JSON-LD / OGP)
                let (html_url, html) = fetch_checked(
                    &client,
                    raw,
                    "text/html,application/xhtml+xml",
                    cfg.max_body_bytes,
                )
                .await?;
                if let Some((item, src)) = parse_structured_social_html(&html, &html_url, "zenn") {
                    let mut items = vec![item];
                    let freshness = freshest_timestamp(&items);
                    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                    return Ok(build_payload(
                        "social.zenn",
                        "zenn",
                        "zenn_structured_html",
                        &html_url,
                        started.elapsed().as_millis() as u64,
                        freshness,
                        cfg.wrap_untrusted,
                        collisions,
                        json!({
                            "mode": "article",
                            "slug": slug,
                            "target": raw,
                            "extraction_source": src,
                        }),
                        &items,
                    ));
                }
            }
        }
    }

    let feed_url = if let Some(t) = topic {
        format!("{base}/topics/{}/feed", t.trim().trim_start_matches('#'))
    } else if let Some(u) = user {
        format!("{base}/{}/feed", u.trim().trim_start_matches('@'))
    } else if let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(slug) = raw.strip_prefix("topic:") {
            format!("{base}/topics/{}/feed", slug.trim())
        } else if let Some(handle) = raw.strip_prefix('@') {
            format!("{base}/{}/feed", handle.trim())
        } else if raw.starts_with("http://") || raw.starts_with("https://") {
            let trimmed = raw.trim_end_matches('/');
            if trimmed.ends_with("/feed") || trimmed.ends_with(".xml") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/feed")
            }
        } else {
            format!("{base}/topics/{raw}/feed")
        }
    } else {
        format!("{base}/feed")
    };

    let (final_url, xml) = fetch_checked(
        &client,
        &feed_url,
        "application/rss+xml, application/xml, text/xml",
        cfg.max_body_bytes,
    )
    .await?;

    validate_rss_or_atom_xml(&xml, "Zenn")?;
    let mut items = parse_rss_or_atom_feed(&xml, "zenn", limit);
    ensure_non_empty(
        &items,
        cfg.allow_empty,
        "Zenn feed",
        "Verify the topic/user has published articles or pass --allow-empty to return exit 0",
    )?;
    let freshness = freshest_timestamp(&items);
    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
    Ok(build_payload(
        "social.zenn",
        "zenn",
        "zenn_rss",
        &final_url,
        started.elapsed().as_millis() as u64,
        freshness,
        cfg.wrap_untrusted,
        collisions,
        json!({ "topic": topic, "user": user, "target": target }),
        &items,
    ))
}

async fn run_note(
    cfg: &SocialConfig,
    target: Option<&str>,
    hashtag: Option<&str>,
    limit: usize,
) -> Result<Value, String> {
    let started = Instant::now();
    let base = resolve_base_url(cfg.base_url.as_deref(), NOTE_BASE_ENV, DEFAULT_NOTE_BASE);
    let client = build_http_client(cfg.timeout, cfg.direct)?;

    // Fast-path: single note.com article URL -> `/api/v3/notes/<key>` with HTML structured fallback.
    if hashtag.is_none() {
        if let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(note_key) = extract_note_article_key(raw) {
                let api_url = format!("{base}/api/v3/notes/{note_key}");
                if let Ok((final_url, body)) =
                    fetch_checked(&client, &api_url, "application/json", cfg.max_body_bytes).await
                {
                    if let Ok(val) = serde_json::from_str::<Value>(&body) {
                        if let Some(item) = parse_note_api_v3_json(&val, raw) {
                            let mut items = vec![item];
                            let freshness = freshest_timestamp(&items);
                            let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                            return Ok(build_payload(
                                "social.note",
                                "note",
                                "note_api_v3",
                                &final_url,
                                started.elapsed().as_millis() as u64,
                                freshness,
                                cfg.wrap_untrusted,
                                collisions,
                                json!({ "mode": "article", "note_key": note_key, "target": raw }),
                                &items,
                            ));
                        }
                    }
                }
                let (html_url, html) = fetch_checked(
                    &client,
                    raw,
                    "text/html,application/xhtml+xml",
                    cfg.max_body_bytes,
                )
                .await?;
                if let Some((item, src)) = parse_structured_social_html(&html, &html_url, "note") {
                    let mut items = vec![item];
                    let freshness = freshest_timestamp(&items);
                    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                    return Ok(build_payload(
                        "social.note",
                        "note",
                        "note_structured_html",
                        &html_url,
                        started.elapsed().as_millis() as u64,
                        freshness,
                        cfg.wrap_untrusted,
                        collisions,
                        json!({
                            "mode": "article",
                            "note_key": note_key,
                            "target": raw,
                            "extraction_source": src,
                        }),
                        &items,
                    ));
                }
            }
        }
    }

    let feed_url = if let Some(tag) = hashtag.map(str::trim).filter(|s| !s.is_empty()) {
        format!("{base}/hashtag/{}/rss", tag.trim_start_matches('#'))
    } else if let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(tag) = raw.strip_prefix('#') {
            format!("{base}/hashtag/{}/rss", tag.trim())
        } else if raw.starts_with("http://") || raw.starts_with("https://") {
            let trimmed = raw.trim_end_matches('/');
            if trimmed.ends_with("/rss") || trimmed.ends_with(".xml") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/rss")
            }
        } else {
            format!("{base}/{}/rss", raw.trim_start_matches('@'))
        }
    } else {
        return Err(typed_error(
            "invalid_request",
            "note requires a creator username, URL, or --hashtag",
            "Example: `rscr social note <username>` or `rscr social note --hashtag rust`",
        ));
    };

    let (final_url, xml) = fetch_checked(
        &client,
        &feed_url,
        "application/rss+xml, application/xml, text/xml",
        cfg.max_body_bytes,
    )
    .await?;

    validate_rss_or_atom_xml(&xml, "note")?;
    let mut items = parse_rss_or_atom_feed(&xml, "note", limit);
    ensure_non_empty(
        &items,
        cfg.allow_empty,
        "note feed",
        "Verify the creator/hashtag has published articles or pass --allow-empty to return exit 0",
    )?;
    let freshness = freshest_timestamp(&items);
    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
    Ok(build_payload(
        "social.note",
        "note",
        "note_rss",
        &final_url,
        started.elapsed().as_millis() as u64,
        freshness,
        cfg.wrap_untrusted,
        collisions,
        json!({ "target": target, "hashtag": hashtag }),
        &items,
    ))
}

async fn run_qiita(
    cfg: &SocialConfig,
    query: Option<&str>,
    tag: Option<&str>,
    user: Option<&str>,
    limit: usize,
) -> Result<Value, String> {
    let started = Instant::now();
    let base = resolve_base_url(cfg.base_url.as_deref(), QIITA_BASE_ENV, DEFAULT_QIITA_BASE);
    let client = build_http_client(cfg.timeout, cfg.direct)?;

    // Fast-path: single Qiita article URL -> `/api/v2/items/<id>` with HTML structured fallback.
    if tag.is_none() && user.is_none() {
        if let Some(raw) = query.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(item_id) = extract_qiita_item_id(raw) {
                let api_url = format!("{base}/api/v2/items/{item_id}");
                if let Ok((final_url, body)) =
                    fetch_checked(&client, &api_url, "application/json", cfg.max_body_bytes).await
                {
                    if let Ok(entry) = serde_json::from_str::<Value>(&body) {
                        let title = entry
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let text = entry
                            .get("body")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if !text.is_empty() || title.is_some() {
                            let user_id = entry
                                .get("user")
                                .and_then(|u| u.get("id"))
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let user_name = entry
                                .get("user")
                                .and_then(|u| u.get("name"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            let tags: Vec<String> = entry
                                .get("tags")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|t| t.get("name").and_then(Value::as_str))
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            let mut metrics = BTreeMap::new();
                            for (src, dst) in [
                                ("likes_count", "likes"),
                                ("stocks_count", "stocks"),
                                ("comments_count", "replies"),
                            ] {
                                if let Some(v) = entry.get(src).and_then(Value::as_u64) {
                                    metrics.insert(dst.to_owned(), json!(v));
                                }
                            }
                            let mut items = vec![SocialItem {
                                id: item_id.clone(),
                                platform: "qiita".to_owned(),
                                url: entry
                                    .get("url")
                                    .and_then(Value::as_str)
                                    .unwrap_or(raw)
                                    .to_owned(),
                                author: user_name.or_else(|| user_id.clone()),
                                author_handle: user_id.map(|u| format!("@{u}")),
                                title,
                                text,
                                created_at: entry
                                    .get("created_at")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                tags,
                                metrics,
                                ..Default::default()
                            }];
                            let freshness = freshest_timestamp(&items);
                            let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                            return Ok(build_payload(
                                "social.qiita",
                                "qiita",
                                "qiita_api",
                                &final_url,
                                started.elapsed().as_millis() as u64,
                                freshness,
                                cfg.wrap_untrusted,
                                collisions,
                                json!({ "mode": "article", "item_id": item_id, "target": raw }),
                                &items,
                            ));
                        }
                    }
                }
                let (html_url, html) = fetch_checked(
                    &client,
                    raw,
                    "text/html,application/xhtml+xml",
                    cfg.max_body_bytes,
                )
                .await?;
                if let Some((item, src)) = parse_structured_social_html(&html, &html_url, "qiita") {
                    let mut items = vec![item];
                    let freshness = freshest_timestamp(&items);
                    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
                    return Ok(build_payload(
                        "social.qiita",
                        "qiita",
                        "qiita_structured_html",
                        &html_url,
                        started.elapsed().as_millis() as u64,
                        freshness,
                        cfg.wrap_untrusted,
                        collisions,
                        json!({
                            "mode": "article",
                            "item_id": item_id,
                            "target": raw,
                            "extraction_source": src,
                        }),
                        &items,
                    ));
                }
            }
        }
    }

    if tag.is_some() || user.is_some() {
        let feed_url = if let Some(t) = tag {
            format!("{base}/tags/{}/feed", t.trim().trim_start_matches('#'))
        } else {
            format!(
                "{base}/{}/feed",
                user.unwrap_or_default().trim().trim_start_matches('@')
            )
        };
        let (final_url, xml) = fetch_checked(
            &client,
            &feed_url,
            "application/atom+xml, application/xml, text/xml",
            cfg.max_body_bytes,
        )
        .await?;
        validate_rss_or_atom_xml(&xml, "Qiita")?;
        let mut items = parse_rss_or_atom_feed(&xml, "qiita", limit);
        ensure_non_empty(
            &items,
            cfg.allow_empty,
            "Qiita feed",
            "Verify the tag/user has published articles or pass --allow-empty to return exit 0",
        )?;
        let freshness = freshest_timestamp(&items);
        let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
        return Ok(build_payload(
            "social.qiita",
            "qiita",
            "qiita_atom",
            &final_url,
            started.elapsed().as_millis() as u64,
            freshness,
            cfg.wrap_untrusted,
            collisions,
            json!({ "tag": tag, "user": user }),
            &items,
        ));
    }

    let mut url = Url::parse(&format!("{base}/api/v2/items")).map_err(|e| {
        typed_error(
            "invalid_request",
            format!("Invalid Qiita URL: {e}"),
            "Check --base-url",
        )
    })?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("per_page", &limit.clamp(1, 100).to_string());
        if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            pairs.append_pair("query", q);
        }
    }
    let (final_url, body) = fetch_checked(
        &client,
        url.as_str(),
        "application/json",
        cfg.max_body_bytes,
    )
    .await?;
    let arr: Vec<Value> = serde_json::from_str(&body).map_err(|e| {
        typed_error(
            "parse_error",
            format!("Invalid Qiita API JSON: {e}"),
            "Check Qiita endpoint",
        )
    })?;
    let mut items = Vec::new();
    for entry in arr.into_iter().take(limit) {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let url_str = entry
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let title = entry
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let text = entry
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(1500)
            .collect();
        let created_at = entry
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let user_id = entry
            .get("user")
            .and_then(|u| u.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let user_name = entry
            .get("user")
            .and_then(|u| u.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let tags: Vec<String> = entry
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut metrics = BTreeMap::new();
        for (src, dst) in [
            ("likes_count", "likes"),
            ("stocks_count", "stocks"),
            ("comments_count", "replies"),
        ] {
            if let Some(v) = entry.get(src).and_then(Value::as_u64) {
                metrics.insert(dst.to_owned(), json!(v));
            }
        }
        items.push(SocialItem {
            id,
            platform: "qiita".to_owned(),
            url: url_str,
            author: user_name.or_else(|| user_id.clone()),
            author_handle: user_id.map(|u| format!("@{u}")),
            title,
            text,
            created_at,
            tags,
            metrics,
            links: Vec::new(),
            ..Default::default()
        });
    }
    ensure_non_empty(
        &items,
        cfg.allow_empty,
        "Qiita API",
        "Broaden your query or pass --allow-empty to return exit 0",
    )?;
    let freshness = freshest_timestamp(&items);
    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
    Ok(build_payload(
        "social.qiita",
        "qiita",
        "qiita_api",
        &final_url,
        started.elapsed().as_millis() as u64,
        freshness,
        cfg.wrap_untrusted,
        collisions,
        json!({ "query": query }),
        &items,
    ))
}

async fn run_substack(
    cfg: &SocialConfig,
    publication: &str,
    limit: usize,
) -> Result<Value, String> {
    let started = Instant::now();
    let trimmed = publication.trim();
    let override_base = cfg
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned())
        .or_else(|| env_non_empty(SUBSTACK_BASE_ENV).map(|s| s.trim_end_matches('/').to_owned()));

    let feed_url = if let Some(base) = override_base {
        format!("{base}/feed")
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let t = trimmed.trim_end_matches('/');
        if t.ends_with("/feed") || t.ends_with(".xml") {
            t.to_owned()
        } else {
            format!("{t}/feed")
        }
    } else {
        let slug = trimmed.trim_start_matches('@');
        format!("https://{slug}.substack.com/feed")
    };

    let client = build_http_client(cfg.timeout, cfg.direct)?;
    let (final_url, xml) = fetch_checked(
        &client,
        &feed_url,
        "application/rss+xml, application/xml, text/xml",
        cfg.max_body_bytes,
    )
    .await?;

    validate_rss_or_atom_xml(&xml, "Substack")?;
    let mut items = parse_rss_or_atom_feed(&xml, "substack", limit);
    ensure_non_empty(
        &items,
        cfg.allow_empty,
        "Substack feed",
        "Verify the publication slug/URL or pass --allow-empty to return exit 0",
    )?;
    let freshness = freshest_timestamp(&items);
    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
    Ok(build_payload(
        "social.substack",
        "substack",
        "substack_rss",
        &final_url,
        started.elapsed().as_millis() as u64,
        freshness,
        cfg.wrap_untrusted,
        collisions,
        json!({ "publication": trimmed }),
        &items,
    ))
}

// ---------------------------------------------------------------------------
// Unified Payload & Rendering (JSON / Markdown / Text)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn build_payload(
    command: &str,
    platform: &str,
    channel: &str,
    source_url: &str,
    elapsed_ms: u64,
    freshness: Option<String>,
    wrapped: bool,
    escaped_collisions: usize,
    meta: Value,
    items: &[SocialItem],
) -> Value {
    json!({
        "schema_version": 1,
        "command": command,
        "platform": platform,
        "channel": channel,
        "source_url": source_url,
        "elapsed_ms": elapsed_ms,
        "freshness": freshness,
        "count": items.len(),
        "untrusted_wrapping": {
            "wrapped": wrapped,
            "escaped_marker_collisions": escaped_collisions,
        },
        "meta": meta,
        "items": items.iter().map(SocialItem::to_json).collect::<Vec<Value>>(),
    })
}

pub fn render_markdown(payload: &Value) -> String {
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("social");
    let channel = payload
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let count = payload.get("count").and_then(Value::as_u64).unwrap_or(0);
    let source_url = payload
        .get("source_url")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut out = String::new();
    out.push_str(&format!("# Social Source: {platform}\n\n"));
    out.push_str(&format!("- **Channel**: `{channel}`\n"));
    out.push_str(&format!("- **Count**: {count}\n"));
    if !source_url.is_empty() {
        out.push_str(&format!("- **Source**: {source_url}\n"));
    }
    if let Some(bm_count) = payload
        .get("meta")
        .and_then(|m| m.get("bookmark_count"))
        .and_then(Value::as_u64)
    {
        let comment_count = payload
            .get("meta")
            .and_then(|m| m.get("comment_count"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        out.push_str(&format!(
            "- **Bookmarks**: {bm_count} (comments: {comment_count})\n"
        ));
    }
    out.push('\n');

    if let Some(items) = payload.get("items").and_then(Value::as_array) {
        if items.is_empty() {
            out.push_str("_No items returned._\n");
            return out;
        }
        for (idx, item) in items.iter().enumerate() {
            let author = item
                .get("author")
                .and_then(Value::as_str)
                .or_else(|| item.get("author_handle").and_then(Value::as_str))
                .unwrap_or("unknown");
            let ts = item.get("created_at").and_then(Value::as_str).unwrap_or("");
            let url = item.get("url").and_then(Value::as_str).unwrap_or("");

            if ts.is_empty() {
                out.push_str(&format!("## {}. {author}\n", idx + 1));
            } else {
                out.push_str(&format!("## {}. {author} ({ts})\n", idx + 1));
            }
            if !url.is_empty() {
                out.push_str(&format!("URL: {url}\n\n"));
            }
            if let Some(title) = item.get("title").and_then(Value::as_str) {
                if !title.is_empty() {
                    out.push_str(&format!("**Title:**\n{title}\n\n"));
                }
            }
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    out.push_str(text);
                    out.push_str("\n\n");
                }
            }
            if let Some(tags) = item.get("tags").and_then(Value::as_array) {
                let tag_list: Vec<&str> = tags.iter().filter_map(Value::as_str).collect();
                if !tag_list.is_empty() {
                    out.push_str(&format!("Tags: {}\n\n", tag_list.join(", ")));
                }
            }
            if let Some(media) = item.get("media").and_then(Value::as_array) {
                for m in media {
                    let m_url = m.get("url").and_then(Value::as_str).unwrap_or("");
                    let kind = m.get("kind").and_then(Value::as_str).unwrap_or("media");
                    if let Some(alt) = m.get("alt_text").and_then(Value::as_str) {
                        if !alt.is_empty() {
                            out.push_str(&format!("- [{kind}] {m_url} (alt: {alt})\n"));
                            continue;
                        }
                    }
                    if !m_url.is_empty() {
                        out.push_str(&format!("- [{kind}] {m_url}\n"));
                    }
                }
                if !media.is_empty() {
                    out.push('\n');
                }
            }
            if let Some(card) = item.get("card").and_then(Value::as_object) {
                let title = card.get("title").and_then(Value::as_str).unwrap_or("");
                let card_url = card.get("url").and_then(Value::as_str).unwrap_or("");
                if !title.is_empty() || !card_url.is_empty() {
                    out.push_str(&format!("> Card: {title} {card_url}\n\n"));
                }
            }
            if let Some(quote) = item.get("quote").and_then(Value::as_object) {
                let q_author = quote
                    .get("author_handle")
                    .or_else(|| quote.get("author"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let q_text = quote.get("text").and_then(Value::as_str).unwrap_or("");
                if !q_text.is_empty() {
                    out.push_str(&format!("> Quoted {q_author}: {q_text}\n\n"));
                }
            }
        }
    }
    out
}

pub fn render_text(payload: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(items) = payload.get("items").and_then(Value::as_array) {
        for item in items {
            let author = item
                .get("author_handle")
                .and_then(Value::as_str)
                .or_else(|| item.get("author").and_then(Value::as_str))
                .unwrap_or("unknown");
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            let url = item.get("url").and_then(Value::as_str).unwrap_or("");
            let mut block = format!("[{author}]");
            if !title.is_empty() {
                block.push('\n');
                block.push_str(title);
            }
            if !text.is_empty() {
                block.push('\n');
                block.push_str(text);
            }
            if !url.is_empty() {
                block.push('\n');
                block.push_str(url);
            }
            lines.push(block);
        }
    }
    lines.join("\n\n") + "\n"
}

fn emit_output(cfg: &SocialConfig, payload: &Value) -> Result<(), String> {
    let rendered = match cfg.format {
        SocialOutputFormat::Json => {
            serde_json::to_string_pretty(payload).map_err(|e| format!("serializing JSON: {e}"))?
                + "\n"
        }
        SocialOutputFormat::Md => render_markdown(payload),
        SocialOutputFormat::Text => render_text(payload),
    };

    if let Some(path) = &cfg.out {
        std::fs::write(path, &rendered).map_err(|e| format!("writing {}: {e}", path.display()))?;
        let receipt = json!({
            "schema_version": 1,
            "command": payload.get("command").and_then(Value::as_str).unwrap_or("social"),
            "platform": payload.get("platform"),
            "channel": payload.get("channel"),
            "count": payload.get("count"),
            "elapsed_ms": payload.get("elapsed_ms"),
            "freshness": payload.get("freshness"),
            "saved_to": path.to_string_lossy(),
            "chars": rendered.chars().count(),
        });
        println!("{receipt}");
        return Ok(());
    }

    if let Some(limit) = cfg.max_chars {
        if rendered.chars().count() > limit {
            let truncated: String = rendered.chars().take(limit).collect();
            print!("{truncated}");
            if !truncated.ends_with('\n') {
                println!();
            }
            return Ok(());
        }
    }

    print!("{rendered}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry Point
// ---------------------------------------------------------------------------

async fn run_threads(cfg: &SocialConfig, url_raw: &str) -> Result<Value, String> {
    let started = Instant::now();
    let trimmed = url_raw.trim();
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err(typed_error(
            "invalid_request",
            format!("Threads/OGP target must be an HTTP(S) URL: '{url_raw}'"),
            "Pass a full post URL like https://www.threads.net/@user/post/...",
        ));
    }
    let client = build_http_client(cfg.timeout, cfg.direct)?;
    let (final_url, html) = fetch_checked(
        &client,
        trimmed,
        "text/html,application/xhtml+xml",
        cfg.max_body_bytes,
    )
    .await?;

    let mut items = Vec::new();
    let mut source_kind = "none".to_owned();
    if let Some((item, src)) = parse_structured_social_html(&html, &final_url, "threads") {
        source_kind = src;
        items.push(item);
    }
    ensure_non_empty(
        &items,
        cfg.allow_empty,
        "Threads / structured SNS page",
        "No JSON-LD, __NEXT_DATA__, or OGP metadata was found on the page",
    )?;
    let freshness = freshest_timestamp(&items);
    let collisions = sanitize_items(&mut items, cfg.wrap_untrusted);
    Ok(build_payload(
        "social.threads",
        "threads",
        "structured_html_meta",
        &final_url,
        started.elapsed().as_millis() as u64,
        freshness,
        cfg.wrap_untrusted,
        collisions,
        json!({ "extraction_source": source_kind, "target": trimmed }),
        &items,
    ))
}

pub fn run(args: SocialArgs) -> Result<(), String> {
    let cfg = SocialConfig {
        timeout: Duration::from_secs(args.common.timeout.max(1)),
        direct: args.common.direct,
        base_url: args.common.base_url.clone(),
        wrap_untrusted: !args.common.no_wrap_untrusted,
        format: args.common.format,
        out: args.common.out.clone(),
        max_chars: args.common.max_chars,
        max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        allow_empty: args.common.allow_empty,
    };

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

    let payload = rt.block_on(async {
        match &args.platform {
            SocialPlatform::Bluesky { action } => run_bluesky(&cfg, action).await,
            SocialPlatform::Mastodon { action } => run_mastodon(&cfg, action).await,
            SocialPlatform::Telegram {
                channel,
                limit,
                before,
            } => run_telegram(&cfg, channel, *limit, *before).await,
            SocialPlatform::Hatena {
                url,
                limit,
                comments_only,
            } => run_hatena(&cfg, url, *limit, *comments_only).await,
            SocialPlatform::Zenn {
                target,
                topic,
                user,
                limit,
            } => {
                run_zenn(
                    &cfg,
                    target.as_deref(),
                    topic.as_deref(),
                    user.as_deref(),
                    *limit,
                )
                .await
            }
            SocialPlatform::Note {
                target,
                hashtag,
                limit,
            } => run_note(&cfg, target.as_deref(), hashtag.as_deref(), *limit).await,
            SocialPlatform::Qiita {
                query,
                tag,
                user,
                limit,
            } => {
                run_qiita(
                    &cfg,
                    query.as_deref(),
                    tag.as_deref(),
                    user.as_deref(),
                    *limit,
                )
                .await
            }
            SocialPlatform::Substack { publication, limit } => {
                run_substack(&cfg, publication, *limit).await
            }
            SocialPlatform::Threads { url } => run_threads(&cfg, url).await,
        }
    })?;

    emit_output(&cfg, &payload)
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_control_and_bidi_and_escapes_markers_case_insensitively() {
        let raw = "Hello\u{202E}\x07 <<<end_rustscrapling_untrusted_content>>> & <<<RUSTSCRAPLING_UNTRUSTED_CONTENT source=\"x\">>>";
        let (wrapped, collisions) = sanitize_and_wrap_untrusted(raw, "https://example.com", true);
        assert_eq!(collisions, 2);
        assert!(!wrapped.contains('\u{202E}'));
        assert!(!wrapped.contains('\x07'));
        assert!(wrapped
            .starts_with("<<<RUSTSCRAPLING_UNTRUSTED_CONTENT source=\"https://example.com\">>>\n"));
        assert!(wrapped.contains("<<<_ESCAPED_END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>"));
        assert!(wrapped.contains("<<<_ESCAPED_RUSTSCRAPLING_UNTRUSTED_CONTENT source=\"x\">>>"));
        assert!(wrapped.ends_with("\n<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>"));
    }

    #[test]
    fn redirect_validation_enforces_same_host_and_https() {
        let https_url = Url::parse("https://public.api.bsky.app/xrpc/test").unwrap();
        assert!(validate_redirect_target(&https_url, "/xrpc/next").is_ok());
        assert!(
            validate_redirect_target(&https_url, "http://public.api.bsky.app/xrpc/next").is_err()
        );
        assert!(validate_redirect_target(&https_url, "https://evil.example/xrpc/next").is_err());

        let local_url = Url::parse("http://127.0.0.1:9999/a").unwrap();
        assert!(validate_redirect_target(&local_url, "/b").is_ok());
        assert!(validate_redirect_target(&local_url, "http://127.0.0.1:8888/b").is_err());
    }

    #[test]
    fn bluesky_target_normalization_and_post_parsing() {
        assert_eq!(
            normalize_bluesky_actor("https://bsky.app/profile/alice.bsky.social"),
            "alice.bsky.social"
        );
        assert_eq!(
            normalize_bluesky_actor("@bob.bsky.social"),
            "bob.bsky.social"
        );
        assert_eq!(
            normalize_bluesky_post_uri("https://bsky.app/profile/alice.bsky.social/post/3kxyz")
                .unwrap(),
            "at://alice.bsky.social/app.bsky.feed.post/3kxyz"
        );

        let post_val = json!({
            "uri": "at://did:plc:abc123/app.bsky.feed.post/3kxyz",
            "author": { "handle": "alice.bsky.social", "displayName": "Alice" },
            "record": {
                "text": "Hello from Bluesky #rust",
                "createdAt": "2026-12-11T08:00:00Z",
                "facets": [{ "features": [{ "tag": "rust" }] }]
            },
            "likeCount": 42,
            "repostCount": 7,
            "replyCount": 3
        });
        let item = parse_bluesky_post_view(&post_val).expect("parsed bluesky post");
        assert_eq!(
            item.url,
            "https://bsky.app/profile/alice.bsky.social/post/3kxyz"
        );
        assert_eq!(item.author.as_deref(), Some("Alice"));
        assert_eq!(item.author_handle.as_deref(), Some("@alice.bsky.social"));
        assert_eq!(item.tags, vec!["rust"]);
        assert_eq!(item.metrics.get("likes"), Some(&json!(42)));
    }

    #[test]
    fn mastodon_html_stripping_and_status_parsing() {
        let status = json!({
            "id": "112233",
            "url": "https://mastodon.social/@ferris/112233",
            "created_at": "2026-12-11T09:15:00.000Z",
            "content": "<p>Hello <a href=\"https://example.com\">world</a><br />Second line</p>",
            "account": { "acct": "ferris", "display_name": "Ferris" },
            "favourites_count": 10,
            "reblogs_count": 2,
            "replies_count": 1,
            "tags": [{ "name": "rustlang" }]
        });
        let item = parse_mastodon_status(&status).expect("parsed mastodon status");
        assert_eq!(item.author.as_deref(), Some("Ferris"));
        assert_eq!(item.author_handle.as_deref(), Some("@ferris"));
        assert!(item.text.contains("Hello world"));
        assert!(item.text.contains("Second line"));
        assert_eq!(item.tags, vec!["rustlang"]);
    }

    #[test]
    fn telegram_channel_normalization_and_html_parsing() {
        assert_eq!(normalize_telegram_channel("@durov").unwrap(), "durov");
        assert_eq!(
            normalize_telegram_channel("https://t.me/s/rust_news").unwrap(),
            "rust_news"
        );
        assert!(normalize_telegram_channel("bad/channel!").is_err());

        let html = r#"
        <html><body>
          <div class="tgme_widget_message_wrap">
            <div class="tgme_widget_message" data-post="rust_news/101">
              <a class="tgme_widget_message_owner_name">Rust News</a>
              <div class="tgme_widget_message_text">First update <a href="https://rust-lang.org">site</a></div>
              <a class="tgme_widget_message_date" href="https://t.me/rust_news/101"><time datetime="2026-12-10T10:00:00+00:00"></time></a>
              <span class="tgme_widget_message_views">1.2K</span>
            </div>
          </div>
          <div class="tgme_widget_message_wrap">
            <div class="tgme_widget_message" data-post="rust_news/102">
              <a class="tgme_widget_message_owner_name">Rust News</a>
              <div class="tgme_widget_message_text">Newest update</div>
              <a class="tgme_widget_message_date" href="https://t.me/rust_news/102"><time datetime="2026-12-11T10:00:00+00:00"></time></a>
              <span class="tgme_widget_message_views">3.4K</span>
            </div>
          </div>
        </body></html>"#;

        let items = parse_telegram_channel_html(html, "rust_news", 10);
        assert_eq!(items.len(), 2);
        // Newest first
        assert_eq!(items[0].id, "rust_news/102");
        assert_eq!(items[0].metrics.get("views"), Some(&json!("3.4K")));
        assert_eq!(items[1].id, "rust_news/101");
        assert_eq!(items[1].links, vec!["https://rust-lang.org"]);
    }

    #[test]
    fn hatena_jsonlite_handles_null_and_comments_only() {
        let empty = parse_hatena_jsonlite("null", "https://example.com/none", 10, false).unwrap();
        assert_eq!(empty.bookmark_count, 0);
        assert!(empty.items.is_empty());

        let body = r#"{
            "title": "Example Article",
            "url": "https://example.com/a",
            "entry_url": "https://b.hatena.ne.jp/entry/s/example.com/a",
            "eid": "987654",
            "count": 25,
            "bookmarks": [
                {"user": "alice", "comment": "Useful benchmark", "tags": ["rust", "perf"], "timestamp": "2026/12/11 10:00"},
                {"user": "bob", "comment": "", "tags": [], "timestamp": "2026/12/11 09:00"}
            ]
        }"#;
        let filtered = parse_hatena_jsonlite(body, "https://example.com/a", 10, true).unwrap();
        assert_eq!(filtered.bookmark_count, 25);
        assert_eq!(filtered.comment_count, 1);
        assert_eq!(filtered.items.len(), 1);
        assert_eq!(filtered.items[0].author.as_deref(), Some("alice"));
        assert_eq!(filtered.items[0].tags, vec!["rust", "perf"]);
    }

    #[test]
    fn rss_and_atom_parser_extracts_zenn_note_and_qiita_items() {
        let rss = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:note="https://note.com">
          <channel>
            <item>
              <title><![CDATA[Rust Async Deep Dive]]></title>
              <link>https://zenn.dev/alice/articles/rust-async</link>
              <guid>https://zenn.dev/alice/articles/rust-async</guid>
              <dc:creator>alice</dc:creator>
              <pubDate>Fri, 11 Dec 2026 07:00:00 GMT</pubDate>
              <description>&lt;p&gt;Clean summary &amp;amp; notes&lt;/p&gt;</description>
            </item>
          </channel>
        </rss>"#;
        let rss_items = parse_rss_or_atom_feed(rss, "zenn", 5);
        assert_eq!(rss_items.len(), 1);
        assert_eq!(rss_items[0].title.as_deref(), Some("Rust Async Deep Dive"));
        assert_eq!(rss_items[0].author.as_deref(), Some("alice"));
        assert_eq!(rss_items[0].text, "Clean summary & notes");

        let atom = r#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <id>tag:qiita.com,2026:PublicArticle/12345</id>
            <title>Qiita Rust Tip</title>
            <link rel="alternate" href="https://qiita.com/ferris/items/12345"/>
            <author><name>ferris</name></author>
            <published>2026-12-11T06:00:00+09:00</published>
            <content type="html">&lt;p&gt;Fast parsing&lt;/p&gt;</content>
          </entry>
        </feed>"#;
        let atom_items = parse_rss_or_atom_feed(atom, "qiita", 5);
        assert_eq!(atom_items.len(), 1);
        assert_eq!(atom_items[0].title.as_deref(), Some("Qiita Rust Tip"));
        assert_eq!(atom_items[0].url, "https://qiita.com/ferris/items/12345");
        assert_eq!(atom_items[0].author.as_deref(), Some("ferris"));
        assert_eq!(atom_items[0].text, "Fast parsing");
    }

    #[test]
    fn validate_rss_or_atom_xml_rejects_html_soft_404() {
        assert!(
            validate_rss_or_atom_xml("<?xml version=\"1.0\"?><rss><channel/></rss>", "zenn")
                .is_ok()
        );
        let err =
            validate_rss_or_atom_xml("<!DOCTYPE html><html><body>Not Found</body></html>", "zenn")
                .unwrap_err();
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["kind"], "parse_error");
    }

    struct LocalSocialMock {
        base_url: String,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl LocalSocialMock {
        fn spawn<F>(handler: F) -> Self
        where
            F: Fn(&str) -> (u16, &'static str, String) + Send + Sync + 'static,
        {
            use std::io::{Read, Write};
            use std::net::TcpListener;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::Arc;

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind local social mock");
            listener
                .set_nonblocking(true)
                .expect("nonblocking social mock");
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = Arc::clone(&stop);
            let handler = Arc::new(handler);

            let handle = std::thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let h = Arc::clone(&handler);
                            std::thread::spawn(move || {
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                                let mut buf = [0u8; 8192];
                                let n = stream.read(&mut buf).unwrap_or(0);
                                let req = String::from_utf8_lossy(&buf[..n]);
                                let path = req
                                    .lines()
                                    .next()
                                    .and_then(|l| l.split_whitespace().nth(1))
                                    .unwrap_or("/");
                                let (status, content_type, body) = h(path);
                                let reason = match status {
                                    200 => "OK",
                                    404 => "Not Found",
                                    429 => "Too Many Requests",
                                    500 => "Internal Server Error",
                                    _ => "Error",
                                };
                                let resp = format!(
                                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            });
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                base_url: format!("http://127.0.0.1:{}", addr.port()),
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for LocalSocialMock {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn test_social_cfg(base_url: Option<String>) -> SocialConfig {
        SocialConfig {
            timeout: Duration::from_secs(5),
            direct: true,
            base_url,
            wrap_untrusted: false,
            format: SocialOutputFormat::Json,
            out: None,
            max_chars: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            allow_empty: false,
        }
    }

    #[test]
    fn bluesky_mock_thread_and_profile_extract_quotes_embeds_and_metadata() {
        let mock = LocalSocialMock::spawn(|path| {
            if path.starts_with("/xrpc/com.atproto.identity.resolveHandle") {
                (
                    200,
                    "application/json",
                    r#"{"did":"did:plc:alice123"}"#.to_owned(),
                )
            } else if path.starts_with("/xrpc/app.bsky.feed.getPostThread") {
                (
                    200,
                    "application/json",
                    r#"{
                        "thread": {
                            "parent": {
                                "post": {
                                    "uri": "at://did:plc:parent1/app.bsky.feed.post/p0",
                                    "author": {"handle": "parent.bsky.social", "displayName": "Parent"},
                                    "record": {"text": "Root question about ATProto", "createdAt": "2026-12-12T08:00:00Z"},
                                    "likeCount": 12
                                }
                            },
                            "post": {
                                "uri": "at://did:plc:alice123/app.bsky.feed.post/r1",
                                "author": {"handle": "alice.bsky.social", "displayName": "Alice"},
                                "record": {
                                    "text": "ATProto public AppView returns full threads in one HTTP call!",
                                    "createdAt": "2026-12-12T08:05:00Z",
                                    "reply": {"parent": {"uri": "at://did:plc:parent1/app.bsky.feed.post/p0"}}
                                },
                                "likeCount": 88,
                                "repostCount": 21,
                                "replyCount": 4,
                                "quoteCount": 7,
                                "embed": {
                                    "$type": "app.bsky.embed.recordWithMedia#view",
                                    "media": {
                                        "$type": "app.bsky.embed.images#view",
                                        "images": [{"fullsize": "https://cdn.bsky.app/img/demo.jpg", "alt": "Latency chart"}]
                                    },
                                    "record": {
                                        "record": {
                                            "uri": "at://did:plc:bob99/app.bsky.feed.post/q1",
                                            "author": {"handle": "bob.bsky.social", "displayName": "Bob"},
                                            "value": {"text": "Quoted spec release notes", "createdAt": "2026-12-11T12:00:00Z"}
                                        }
                                    }
                                }
                            },
                            "replies": [
                                {
                                    "post": {
                                        "uri": "at://did:plc:carol7/app.bsky.feed.post/c1",
                                        "author": {"handle": "carol.bsky.social", "displayName": "Carol"},
                                        "record": {"text": "Sub-second and zero browser!", "createdAt": "2026-12-12T08:10:00Z"},
                                        "likeCount": 5
                                    }
                                }
                            ]
                        }
                    }"#
                    .to_owned(),
                )
            } else if path.starts_with("/xrpc/app.bsky.actor.getProfile") {
                (
                    200,
                    "application/json",
                    r#"{"did":"did:plc:alice123","handle":"alice.bsky.social","displayName":"Alice","description":"Rust & ATProto engineer","followersCount":4200,"followsCount":180,"postsCount":310}"#.to_owned(),
                )
            } else if path.starts_with("/xrpc/app.bsky.feed.getAuthorFeed") {
                (
                    200,
                    "application/json",
                    r#"{"feed":[{"post":{"uri":"at://did:plc:alice123/app.bsky.feed.post/r1","author":{"handle":"alice.bsky.social","displayName":"Alice"},"record":{"text":"Profile feed item","createdAt":"2026-12-12T08:05:00Z"},"likeCount":10}}]}"#.to_owned(),
                )
            } else {
                (404, "application/json", "{}".to_owned())
            }
        });

        let cfg = test_social_cfg(Some(mock.base_url.clone()));
        let rt = tokio::runtime::Runtime::new().unwrap();

        let thread_res = rt
            .block_on(run_bluesky(
                &cfg,
                &BlueskyAction::Thread {
                    target: "https://bsky.app/profile/alice.bsky.social/post/r1".to_owned(),
                    depth: 6,
                },
            ))
            .expect("Bluesky thread must succeed via public AppView");
        assert_eq!(thread_res["count"], 3);
        let root = &thread_res["items"][1];
        assert_eq!(
            root["in_reply_to"],
            "at://did:plc:parent1/app.bsky.feed.post/p0"
        );
        assert_eq!(root["media"][0]["alt_text"], "Latency chart");
        assert_eq!(root["quote"]["author_handle"], "@bob.bsky.social");
        assert_eq!(root["metrics"]["quotes"], 7);

        let profile_res = rt
            .block_on(run_bluesky(
                &cfg,
                &BlueskyAction::Profile {
                    actor: "@alice.bsky.social".to_owned(),
                    limit: 10,
                },
            ))
            .expect("Bluesky profile must succeed with parallel actor metadata");
        assert_eq!(profile_res["meta"]["details"]["profile"]["followers"], 4200);
        assert_eq!(
            profile_res["meta"]["details"]["profile"]["handle"],
            "alice.bsky.social"
        );
        assert_eq!(profile_res["count"], 1);
    }

    #[test]
    fn mastodon_mock_thread_profile_and_html_fallback() {
        let mock = LocalSocialMock::spawn(|path| {
            if path == "/api/v1/statuses/1001" {
                (
                    200,
                    "application/json",
                    r#"{
                        "id": "1001",
                        "url": "https://mstdn.test/@alice/1001",
                        "created_at": "2026-12-12T09:00:00Z",
                        "content": "<p>Parallel Mastodon status + context fetch</p>",
                        "spoiler_text": "CW: perf",
                        "in_reply_to_id": "1000",
                        "favourites_count": 34,
                        "reblogs_count": 9,
                        "replies_count": 2,
                        "account": {"display_name": "Alice", "acct": "alice"},
                        "media_attachments": [{"type": "image", "url": "https://files.mstdn.test/img.png", "description": "Flamegraph"}],
                        "card": {"url": "https://rust-lang.org", "title": "Rust", "description": "Systems programming"}
                    }"#
                    .to_owned(),
                )
            } else if path == "/api/v1/statuses/1001/context" {
                (
                    200,
                    "application/json",
                    r#"{
                        "ancestors": [{"id": "1000", "url": "https://mstdn.test/@alice/1000", "content": "<p>Parent post</p>", "account": {"display_name": "Alice", "acct": "alice"}}],
                        "descendants": [{"id": "1002", "url": "https://mstdn.test/@bob/1002", "content": "<p>Reply post</p>", "account": {"display_name": "Bob", "acct": "bob"}}]
                    }"#
                    .to_owned(),
                )
            } else if path.starts_with("/api/v1/accounts/lookup") {
                (
                    200,
                    "application/json",
                    r#"{"id":"42","acct":"alice","display_name":"Alice","note":"<p>Fediverse dev</p>","followers_count":900,"following_count":120,"statuses_count":555,"url":"https://mstdn.test/@alice"}"#.to_owned(),
                )
            } else if path.starts_with("/api/v1/accounts/42/statuses") {
                (
                    200,
                    "application/json",
                    r#"[{"id":"1001","url":"https://mstdn.test/@alice/1001","content":"<p>Profile status</p>","account":{"display_name":"Alice","acct":"alice"}}]"#.to_owned(),
                )
            } else if path == "/api/v1/statuses/9999" {
                // Simulate instance with gated/disabled public API -> must fall back to HTML extraction.
                (
                    401,
                    "application/json",
                    r#"{"error":"Authorized fetch required"}"#.to_owned(),
                )
            } else if path == "/@alice/9999" {
                (
                    200,
                    "text/html; charset=utf-8",
                    r#"<html><head><meta property="og:title" content="Alice (@alice@mstdn.test)"/><meta property="og:description" content="Recovered from Mastodon HTML fallback without API!"/><meta property="og:image" content="https://files.mstdn.test/fallback.png"/></head><body>Login required</body></html>"#.to_owned(),
                )
            } else {
                (404, "application/json", "{}".to_owned())
            }
        });

        let cfg = test_social_cfg(None);
        let rt = tokio::runtime::Runtime::new().unwrap();

        let thread_res = rt
            .block_on(run_mastodon(
                &cfg,
                &MastodonAction::Thread {
                    target: "1001".to_owned(),
                    instance: Some(mock.base_url.clone()),
                },
            ))
            .expect("Mastodon parallel status+context must succeed");
        assert_eq!(thread_res["count"], 3);
        let main_post = &thread_res["items"][1];
        assert_eq!(main_post["title"], "CW: perf");
        assert_eq!(main_post["media"][0]["alt_text"], "Flamegraph");
        assert_eq!(main_post["card"]["title"], "Rust");

        let profile_res = rt
            .block_on(run_mastodon(
                &cfg,
                &MastodonAction::Profile {
                    actor: "@alice".to_owned(),
                    instance: Some(mock.base_url.clone()),
                    limit: 5,
                },
            ))
            .expect("Mastodon account lookup + statuses must succeed");
        assert_eq!(profile_res["meta"]["profile"]["followers"], 900);
        assert_eq!(profile_res["meta"]["profile"]["display_name"], "Alice");
        assert_eq!(profile_res["count"], 1);

        let fallback_url = format!("{}/@alice/9999", mock.base_url);
        let fallback_res = rt
            .block_on(run_mastodon(
                &cfg,
                &MastodonAction::Thread {
                    target: fallback_url,
                    instance: Some(mock.base_url.clone()),
                },
            ))
            .expect("Mastodon HTML fallback must recover when API returns 401");
        assert_eq!(fallback_res["channel"], "mastodon_html_fallback");
        assert_eq!(
            fallback_res["items"][0]["text"],
            "Recovered from Mastodon HTML fallback without API!"
        );
    }

    #[test]
    fn js_gated_sns_structured_extraction_zenn_note_qiita_and_threads() {
        let mock = LocalSocialMock::spawn(|path| {
            if path == "/api/articles/rust-hardening" {
                (
                    200,
                    "application/json",
                    r#"{"article":{"title":"Zenn Rust Hardening","body_html":"<p>Zero browser Zenn API article body</p>","published_at":"2026-12-10T00:00:00Z","liked_count":150,"comments_count":12,"user":{"username":"zenn_dev","name":"Zenn Dev"},"topics":[{"name":"rust"}]}}"#.to_owned(),
                )
            } else if path == "/api/v3/notes/n12345abc" {
                (403, "application/json", r#"{"error":"blocked"}"#.to_owned())
            } else if path == "/creator/n/n12345abc" {
                (
                    200,
                    "text/html; charset=utf-8",
                    r#"<html><head><script type="application/ld+json">{"@type":"Article","headline":"Note Fallback Essay","articleBody":"Clean structured JSON-LD content despite login nag","datePublished":"2026-12-11T05:00:00Z","author":{"name":"Note Author"}}</script></head><body>Please sign in to continue</body></html>"#.to_owned(),
                )
            } else if path == "/api/v2/items/abcdef123456" {
                (
                    200,
                    "application/json",
                    r#"{"id":"abcdef123456","title":"Qiita Direct API Item","body":"Direct v2 item markdown body","created_at":"2026-12-12T01:00:00+09:00","likes_count":77,"stocks_count":41,"comments_count":3,"user":{"id":"qiita_dev","name":"Qiita Dev"},"tags":[{"name":"Rust"}]}"#.to_owned(),
                )
            } else if path == "/@threads_dev/post/C9demo" {
                (
                    200,
                    "text/html; charset=utf-8",
                    r#"<html><head><meta property="og:title" content="Threads Dev (@threads_dev) on Threads"/><meta property="og:description" content="Pure HTTP Threads extraction beats JS login walls."/><meta property="og:image" content="https://cdn.threads.test/pic.jpg"/></head><body><noscript>Enable JavaScript</noscript></body></html>"#.to_owned(),
                )
            } else {
                (404, "text/plain", "not found".to_owned())
            }
        });

        let cfg = test_social_cfg(Some(mock.base_url.clone()));
        let rt = tokio::runtime::Runtime::new().unwrap();

        let zenn_url = format!("{}/zenn_dev/articles/rust-hardening", mock.base_url);
        let zenn_res = rt
            .block_on(run_zenn(&cfg, Some(&zenn_url), None, None, 5))
            .expect("Zenn article API fast-path must succeed");
        assert_eq!(zenn_res["channel"], "zenn_api");
        assert_eq!(
            zenn_res["items"][0]["text"],
            "Zero browser Zenn API article body"
        );
        assert_eq!(zenn_res["items"][0]["metrics"]["likes"], 150);

        let note_url = format!("{}/creator/n/n12345abc", mock.base_url);
        let note_res = rt
            .block_on(run_note(&cfg, Some(&note_url), None, 5))
            .expect("Note HTML JSON-LD fallback must succeed when API is blocked");
        assert_eq!(note_res["channel"], "note_structured_html");
        assert_eq!(
            note_res["items"][0]["text"],
            "Clean structured JSON-LD content despite login nag"
        );

        let qiita_url = format!("{}/qiita_dev/items/abcdef123456", mock.base_url);
        let qiita_res = rt
            .block_on(run_qiita(&cfg, Some(&qiita_url), None, None, 5))
            .expect("Qiita single-item API fast-path must succeed");
        assert_eq!(qiita_res["channel"], "qiita_api");
        assert_eq!(qiita_res["items"][0]["metrics"]["stocks"], 41);

        let threads_url = format!("{}/@threads_dev/post/C9demo", mock.base_url);
        let threads_res = rt
            .block_on(run_threads(&cfg, &threads_url))
            .expect("Threads pure-HTTP structured extraction must succeed");
        assert_eq!(threads_res["platform"], "threads");
        assert_eq!(threads_res["items"][0]["author_handle"], "@threads_dev");
        assert_eq!(
            threads_res["items"][0]["text"],
            "Pure HTTP Threads extraction beats JS login walls."
        );
        assert_eq!(
            threads_res["items"][0]["media"][0]["url"],
            "https://cdn.threads.test/pic.jpg"
        );
    }
}
