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
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest, HttpResponse};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::{json, Map, Value};
use url::Url;

use crate::policy;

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

const RAW_START_PREFIX: &str = "<<<RUSTSCRAPLING_UNTRUSTED_CONTENT";
const RAW_END_PREFIX: &str = "<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT";
const UNTRUSTED_END_MARKER: &str = "<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>";
const ESCAPED_START_PREFIX: &str = "<<<_ESCAPED_RUSTSCRAPLING_UNTRUSTED_CONTENT";
const ESCAPED_END_PREFIX: &str = "<<<_ESCAPED_END_RUSTSCRAPLING_UNTRUSTED_CONTENT";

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
}

// ---------------------------------------------------------------------------
// Core Data Model & Errors
// ---------------------------------------------------------------------------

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
        if !self.tags.is_empty() {
            map.insert("tags".to_owned(), json!(self.tags));
        }
        if !self.metrics.is_empty() {
            map.insert("metrics".to_owned(), json!(self.metrics));
        }
        if !self.links.is_empty() {
            map.insert("links".to_owned(), json!(self.links));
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
}

fn typed_error(kind: &str, message: impl AsRef<str>, hint: impl AsRef<str>) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message.as_ref(),
            "hint": hint.as_ref(),
        }
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Untrusted Content Sanitization & Wrapping
// ---------------------------------------------------------------------------

/// Strip C0/C1 control characters (preserving `\n` and `\t`) and Unicode
/// bidirectional override/isolate characters to neutralize spoofing/injection.
pub fn strip_control_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let code = ch as u32;
        if ch == '\n' || ch == '\t' {
            out.push(ch);
        } else if ch == '\r'
            || code < 0x20
            || (0x7F..=0x9F).contains(&code)
            || matches!(
                code,
                0x202A..=0x202E | 0x2066..=0x2069 | 0x200E | 0x200F | 0x061C | 0xFEFF
            )
        {
            continue;
        } else {
            out.push(ch);
        }
    }
    out
}

fn sanitize_marker_attr(source: &str) -> String {
    strip_control_chars(source)
        .replace(['"', '\n', '\t', '<', '>'], "_")
        .chars()
        .take(256)
        .collect()
}

/// Case-insensitively escape untrusted-content boundary markers inside payload text.
pub fn escape_untrusted_markers(input: &str) -> (String, usize) {
    let start_pat = RAW_START_PREFIX.as_bytes();
    let end_pat = RAW_END_PREFIX.as_bytes();
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut last = 0usize;
    let mut i = 0usize;
    let mut escaped = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if bytes[i..].len() >= end_pat.len()
                && bytes[i..i + end_pat.len()].eq_ignore_ascii_case(end_pat)
            {
                if escaped == 0 {
                    out.reserve(input.len() + 32);
                }
                out.push_str(&input[last..i]);
                out.push_str(ESCAPED_END_PREFIX);
                i += end_pat.len();
                last = i;
                escaped += 1;
                continue;
            }
            if bytes[i..].len() >= start_pat.len()
                && bytes[i..i + start_pat.len()].eq_ignore_ascii_case(start_pat)
            {
                if escaped == 0 {
                    out.reserve(input.len() + 32);
                }
                out.push_str(&input[last..i]);
                out.push_str(ESCAPED_START_PREFIX);
                i += start_pat.len();
                last = i;
                escaped += 1;
                continue;
            }
        }
        i += 1;
    }

    if escaped == 0 {
        return (input.to_owned(), 0);
    }
    out.push_str(&input[last..]);
    (out, escaped)
}

/// Sanitize and optionally wrap untrusted content in `<<<RUSTSCRAPLING_UNTRUSTED_CONTENT ...>>>`.
pub fn sanitize_and_wrap_untrusted(content: &str, source: &str, wrap: bool) -> (String, usize) {
    let cleaned = strip_control_chars(content);
    let (escaped, count) = escape_untrusted_markers(&cleaned);
    if !wrap {
        return (escaped, count);
    }
    let start_marker = format!(
        "{RAW_START_PREFIX} source=\"{}\">>>",
        sanitize_marker_attr(source)
    );
    let wrapped = if escaped.is_empty() {
        format!("{start_marker}\n{UNTRUSTED_END_MARKER}")
    } else if escaped.ends_with('\n') {
        format!("{start_marker}\n{escaped}{UNTRUSTED_END_MARKER}")
    } else {
        format!("{start_marker}\n{escaped}\n{UNTRUSTED_END_MARKER}")
    };
    (wrapped, count)
}

fn sanitize_items(items: &mut [SocialItem], wrap: bool) -> usize {
    let mut collisions = 0usize;
    for item in items {
        let source = if item.url.is_empty() {
            item.platform.as_str()
        } else {
            item.url.as_str()
        };
        let (wrapped_text, c1) = sanitize_and_wrap_untrusted(&item.text, source, wrap);
        item.text = wrapped_text;
        collisions += c1;

        if let Some(title) = item.title.take() {
            let (wrapped_title, c2) = sanitize_and_wrap_untrusted(&title, source, wrap);
            item.title = Some(wrapped_title);
            collisions += c2;
        }
        if let Some(author) = item.author.take() {
            let (clean, c3) = escape_untrusted_markers(&strip_control_chars(&author));
            item.author = Some(clean);
            collisions += c3;
        }
        if let Some(handle) = item.author_handle.take() {
            let (clean, c4) = escape_untrusted_markers(&strip_control_chars(&handle));
            item.author_handle = Some(clean);
            collisions += c4;
        }
        for tag in &mut item.tags {
            let (clean, c5) = escape_untrusted_markers(&strip_control_chars(tag));
            *tag = clean;
            collisions += c5;
        }
    }
    collisions
}

// ---------------------------------------------------------------------------
// Safe HTTP Fetch (Same-Host HTTPS Redirects + Body Cap + Error Classification)
// ---------------------------------------------------------------------------

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Enforce same-host and HTTPS-only redirects (loopback HTTP allowed for mocks).
pub fn validate_redirect_target(current: &Url, location: &str) -> Result<Url, String> {
    let next = current.join(location).map_err(|e| {
        typed_error(
            "blocked",
            format!("Invalid redirect Location '{location}': {e}"),
            "Check the upstream endpoint or override --base-url",
        )
    })?;

    let cur_host = current.host_str().unwrap_or("");
    let next_host = next.host_str().unwrap_or("");
    if !cur_host.eq_ignore_ascii_case(next_host)
        || current.port_or_known_default() != next.port_or_known_default()
    {
        return Err(typed_error(
            "blocked",
            format!("Cross-host redirect blocked: {cur_host} -> {next_host}"),
            "Same-host redirects only are permitted for login-free social adapters",
        ));
    }

    match (current.scheme(), next.scheme()) {
        ("https", "https") => Ok(next),
        ("https", other) => Err(typed_error(
            "blocked",
            format!("Non-HTTPS redirect blocked: https -> {other}"),
            "HTTPS downgrade redirects are rejected",
        )),
        ("http", "https") => Ok(next),
        ("http", "http") if is_loopback_host(cur_host) => Ok(next),
        (_, other) => Err(typed_error(
            "blocked",
            format!("Non-HTTPS redirect blocked: scheme '{other}'"),
            "Use an HTTPS endpoint (loopback HTTP is permitted only for local tests)",
        )),
    }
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

fn response_header<'a>(resp: &'a HttpResponse, name: &str) -> Option<&'a str> {
    resp.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn classify_response_error(resp: &HttpResponse, body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    for (k, v) in &resp.headers {
        if k.eq_ignore_ascii_case("cf-mitigated") && v.to_ascii_lowercase().contains("challenge") {
            return Some(typed_error(
                "blocked",
                format!("Bot-wall challenge detected (HTTP {})", resp.status),
                "Try an alternate instance/mirror or retry later",
            ));
        }
    }
    if resp.status != 200 || lower.contains("<html") {
        for marker in BOT_WALL_MARKERS {
            if lower.contains(marker) {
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
    }
    match resp.status {
        200..=299 => None,
        429 => Some(typed_error(
            "rate_limited",
            "HTTP 429 Too Many Requests",
            "Wait briefly and retry, or specify another instance via --base-url",
        )),
        401 | 403 => Some(typed_error(
            "blocked",
            format!("HTTP {} Forbidden", resp.status),
            "Public endpoint refused access; check target visibility or --base-url",
        )),
        404 => Some(typed_error(
            "not_found",
            "HTTP 404 Not Found",
            "Verify the handle, channel, topic, or URL exists",
        )),
        status => Some(typed_error(
            "transport",
            format!("Upstream returned HTTP {status}"),
            "Retry later or override the endpoint with --base-url",
        )),
    }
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

        let (decoded, _) = rustscrapling_http::decode_body_owned(
            &resp.headers,
            resp.body.clone(),
            &resp.final_url,
        );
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

fn resolve_base_url(cli_override: Option<&str>, env_key: &str, default: &str) -> String {
    cli_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned())
        .or_else(|| {
            std::env::var(env_key)
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| default.trim_end_matches('/').to_owned())
}

// ---------------------------------------------------------------------------
// Text / HTML / XML Helpers
// ---------------------------------------------------------------------------

fn decode_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some("&".to_owned()),
                "lt" => Some("<".to_owned()),
                "gt" => Some(">".to_owned()),
                "quot" => Some("\"".to_owned()),
                "apos" => Some("'".to_owned()),
                "nbsp" => Some(" ".to_owned()),
                s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                s if s.starts_with('#') => s[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(val) = decoded {
                out.push_str(&val);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Convert short HTML fragments (Mastodon status content, RSS descriptions, Telegram messages)
/// into clean plain text while preserving paragraph/line breaks.
pub fn html_fragment_to_text(html: &str) -> String {
    if !html.contains('<') && !html.contains('&') {
        return collapse_blank_lines(html.trim());
    }
    let normalized = html
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("</p>", "\n\n")
        .replace("</li>", "\n")
        .replace("</div>", "\n");
    let Ok(dom) = parse_html5(&normalized, &Html5Options::default()) else {
        return collapse_blank_lines(decode_xml_entities(&normalized).trim());
    };
    let Some(root) = dom.document_element() else {
        return collapse_blank_lines(decode_xml_entities(&normalized).trim());
    };
    let text = dom.text_content(root);
    collapse_blank_lines(text.trim())
}

fn collapse_blank_lines(input: &str) -> String {
    let mut lines = Vec::new();
    let mut prev_blank = false;
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !prev_blank && !lines.is_empty() {
                lines.push(String::new());
                prev_blank = true;
            }
        } else {
            lines.push(trimmed.to_owned());
            prev_blank = false;
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn strip_cdata(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|v| v.strip_suffix("]]>"))
    {
        inner
    } else {
        trimmed
    }
}

fn extract_xml_tag(block: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut pos = 0usize;
    while let Some(rel) = block[pos..].find(&open_prefix) {
        let start = pos + rel;
        let after_name = start + open_prefix.len();
        let next_ch = block[after_name..].chars().next();
        if !matches!(next_ch, Some('>' | ' ' | '\t' | '\n' | '\r' | '/')) {
            pos = after_name;
            continue;
        }
        let gt_rel = block[after_name..].find('>')?;
        let gt_pos = after_name + gt_rel;
        if block[..gt_pos].ends_with('/') {
            return Some(String::new());
        }
        let content_start = gt_pos + 1;
        let end_rel = block[content_start..].find(&close_tag)?;
        let raw = &block[content_start..content_start + end_rel];
        let inner = strip_cdata(raw);
        let decoded = if raw.trim().starts_with("<![CDATA[") {
            inner.to_owned()
        } else {
            decode_xml_entities(inner)
        };
        return Some(decoded);
    }
    None
}

fn extract_xml_attr(tag_str: &str, attr: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{attr}={quote}");
        if let Some(idx) = tag_str.find(&needle) {
            let after = &tag_str[idx + needle.len()..];
            if let Some(end) = after.find(quote) {
                return Some(decode_xml_entities(&after[..end]));
            }
        }
    }
    None
}

fn extract_atom_link(block: &str) -> Option<String> {
    let mut pos = 0usize;
    let mut fallback = None;
    while let Some(rel) = block[pos..].find("<link") {
        let start = pos + rel;
        let Some(gt_rel) = block[start..].find('>') else {
            break;
        };
        let tag_str = &block[start..=start + gt_rel];
        if let Some(href) = extract_xml_attr(tag_str, "href") {
            let rel_attr = extract_xml_attr(tag_str, "rel");
            if rel_attr.as_deref().is_none() || rel_attr.as_deref() == Some("alternate") {
                return Some(href);
            }
            if fallback.is_none() {
                fallback = Some(href);
            }
        }
        pos = start + gt_rel + 1;
    }
    fallback
}

fn extract_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find(&open_prefix) {
        let start = pos + rel;
        let after_name = start + open_prefix.len();
        let next_ch = xml[after_name..].chars().next();
        if !matches!(next_ch, Some('>' | ' ' | '\t' | '\n' | '\r')) {
            pos = after_name;
            continue;
        }
        let Some(gt_rel) = xml[after_name..].find('>') else {
            break;
        };
        let content_start = after_name + gt_rel + 1;
        let Some(end_rel) = xml[content_start..].find(&close_tag) else {
            break;
        };
        blocks.push(&xml[content_start..content_start + end_rel]);
        pos = content_start + end_rel + close_tag.len();
    }
    blocks
}

/// Parse RSS 2.0 (`<item>`) or Atom (`<entry>`) feeds into unified `SocialItem` records.
pub fn parse_rss_or_atom_feed(xml: &str, platform: &str, limit: usize) -> Vec<SocialItem> {
    let mut items = Vec::new();
    let rss_blocks = extract_xml_blocks(xml, "item");
    if !rss_blocks.is_empty() {
        for (idx, block) in rss_blocks.into_iter().take(limit).enumerate() {
            let title = extract_xml_tag(block, "title")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let link = extract_xml_tag(block, "link")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            let guid = extract_xml_tag(block, "guid")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if !link.is_empty() {
                        link.clone()
                    } else {
                        format!("{platform}-{}", idx + 1)
                    }
                });
            let author = extract_xml_tag(block, "note:creatorName")
                .or_else(|| extract_xml_tag(block, "dc:creator"))
                .or_else(|| extract_xml_tag(block, "author"))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let created_at = extract_xml_tag(block, "pubDate")
                .or_else(|| extract_xml_tag(block, "dc:date"))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let raw_body = extract_xml_tag(block, "content:encoded")
                .or_else(|| extract_xml_tag(block, "description"))
                .unwrap_or_default();
            let text = html_fragment_to_text(&raw_body);
            let mut tags = Vec::new();
            for cat in extract_xml_blocks(block, "category") {
                let clean = decode_xml_entities(strip_cdata(cat)).trim().to_owned();
                if !clean.is_empty() && !tags.contains(&clean) {
                    tags.push(clean);
                }
            }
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
            });
        }
        return items;
    }

    // Fallback to Atom `<entry>`
    let atom_blocks = extract_xml_blocks(xml, "entry");
    for (idx, block) in atom_blocks.into_iter().take(limit).enumerate() {
        let title = extract_xml_tag(block, "title")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let link = extract_atom_link(block)
            .or_else(|| extract_xml_tag(block, "url"))
            .unwrap_or_default();
        let id = extract_xml_tag(block, "id")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if !link.is_empty() {
                    link.clone()
                } else {
                    format!("{platform}-{}", idx + 1)
                }
            });
        let author = extract_xml_tag(block, "author")
            .and_then(|a| extract_xml_tag(&a, "name").or(Some(a)))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let created_at = extract_xml_tag(block, "published")
            .or_else(|| extract_xml_tag(block, "updated"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let raw_body = extract_xml_tag(block, "content")
            .or_else(|| extract_xml_tag(block, "summary"))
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
            metrics.insert(dst.to_owned(), json!(v));
        }
    }

    let mut links = Vec::new();
    if let Some(embed_uri) = post
        .get("embed")
        .and_then(|e| e.get("external"))
        .and_then(|ext| ext.get("uri"))
        .and_then(Value::as_str)
    {
        links.push(embed_uri.to_owned());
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
    })
}

fn flatten_bsky_thread(node: &Value, out: &mut Vec<SocialItem>) {
    if let Some(parent) = node.get("parent") {
        flatten_bsky_thread(parent, out);
    }
    if let Some(post) = node.get("post") {
        if let Some(item) = parse_bluesky_post_view(post) {
            out.push(item);
        }
    }
    if let Some(replies) = node.get("replies").and_then(Value::as_array) {
        for reply in replies {
            flatten_bsky_thread(reply, out);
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

    let (mut url, mode, meta_extra) = match action {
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
            (u, "search", json!({ "query": query, "sort": sort }))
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
            (u, "profile", json!({ "actor": clean_actor }))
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
            (u, "thread", json!({ "uri": uri, "depth": depth }))
        }
    };

    let _ = &mut url;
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
                flatten_bsky_thread(thread, &mut items);
            }
        }
    }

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
        .map(|s| format!("@{}", s.trim_start_matches('@')));
    let display_name = account
        .and_then(|a| a.get("display_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let raw_html = status.get("content").and_then(Value::as_str).unwrap_or("");
    let text = html_fragment_to_text(raw_html);
    let created_at = status
        .get("created_at")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut metrics = BTreeMap::new();
    for (src, dst) in [
        ("favourites_count", "likes"),
        ("reblogs_count", "reposts"),
        ("replies_count", "replies"),
    ] {
        if let Some(v) = status.get(src).and_then(Value::as_u64) {
            metrics.insert(dst.to_owned(), json!(v));
        }
    }

    let mut tags = Vec::new();
    if let Some(arr) = status.get("tags").and_then(Value::as_array) {
        for t in arr {
            if let Some(name) = t.get("name").and_then(Value::as_str) {
                tags.push(name.to_owned());
            }
        }
    }

    let mut links = Vec::new();
    if let Some(card_url) = status
        .get("card")
        .and_then(|c| c.get("url"))
        .and_then(Value::as_str)
    {
        links.push(card_url.to_owned());
    }

    Some(SocialItem {
        id,
        platform: "mastodon".to_owned(),
        url,
        author: display_name.or_else(|| acct.clone()),
        author_handle: acct,
        title: None,
        text,
        created_at,
        tags,
        metrics,
        links,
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

            let (final_url, status_body) =
                fetch_checked(&client, &status_url, "application/json", cfg.max_body_bytes).await?;
            let root_val: Value = serde_json::from_str(&status_body).map_err(|e| {
                typed_error(
                    "parse_error",
                    format!("Invalid Mastodon status JSON: {e}"),
                    "Check status ID",
                )
            })?;

            let mut items = Vec::new();
            if let Ok((_, ctx_body)) = fetch_checked(
                &client,
                &context_url,
                "application/json",
                cfg.max_body_bytes,
            )
            .await
            {
                if let Ok(ctx_val) = serde_json::from_str::<Value>(&ctx_body) {
                    if let Some(ancestors) = ctx_val.get("ancestors").and_then(Value::as_array) {
                        for st in ancestors {
                            if let Some(item) = parse_mastodon_status(st) {
                                items.push(item);
                            }
                        }
                    }
                    if let Some(root_item) = parse_mastodon_status(&root_val) {
                        items.push(root_item);
                    }
                    if let Some(descendants) = ctx_val.get("descendants").and_then(Value::as_array)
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

fn first_element_id(dom: &Dom, scope: NodeId, selector: &str) -> Option<NodeId> {
    let matches = css(dom, scope, selector).ok()?;
    matches.into_iter().find_map(|sel| match sel {
        Selection::Element(id) => Some(id),
        _ => None,
    })
}

pub fn parse_telegram_channel_html(html: &str, channel: &str, limit: usize) -> Vec<SocialItem> {
    let Ok(dom) = parse_html5(html, &Html5Options::default()) else {
        return Vec::new();
    };
    let Some(root) = dom.document_element() else {
        return Vec::new();
    };
    let Ok(msg_nodes) = css(&dom, root, ".tgme_widget_message") else {
        return Vec::new();
    };
    let mut items = Vec::new();

    for sel in msg_nodes {
        let Selection::Element(msg_id) = sel else {
            continue;
        };
        let data_post = dom.attr(msg_id, "data-post").unwrap_or("").to_owned();
        let post_url = first_element_id(&dom, msg_id, "a.tgme_widget_message_date[href]")
            .and_then(|id| dom.attr(id, "href"))
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if !data_post.is_empty() {
                    format!("https://t.me/{data_post}")
                } else {
                    format!("https://t.me/s/{channel}")
                }
            });

        let author = first_element_id(&dom, msg_id, ".tgme_widget_message_owner_name")
            .map(|id| dom.text_content(id).trim().to_owned())
            .filter(|s| !s.is_empty());

        let text = first_element_id(&dom, msg_id, ".tgme_widget_message_text")
            .map(|id| collapse_blank_lines(&dom.text_content(id)))
            .unwrap_or_default();

        if text.is_empty() && data_post.is_empty() {
            continue;
        }

        let created_at = first_element_id(&dom, msg_id, "time[datetime]")
            .and_then(|id| dom.attr(id, "datetime"))
            .map(str::to_owned);

        let mut metrics = BTreeMap::new();
        if let Some(views) = first_element_id(&dom, msg_id, ".tgme_widget_message_views")
            .map(|id| dom.text_content(id).trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            metrics.insert("views".to_owned(), json!(views));
        }

        let mut links = Vec::new();
        if let Ok(anchors) = css(&dom, msg_id, ".tgme_widget_message_text a[href]") {
            for a_sel in anchors {
                if let Selection::Element(a_id) = a_sel {
                    if let Some(href) = dom.attr(a_id, "href") {
                        if (href.starts_with("http://") || href.starts_with("https://"))
                            && !links.iter().any(|l| l == href)
                        {
                            links.push(href.to_owned());
                        }
                    }
                }
            }
        }

        items.push(SocialItem {
            id: if data_post.is_empty() {
                format!("{channel}/{}", items.len() + 1)
            } else {
                data_post
            },
            platform: "telegram".to_owned(),
            url: post_url,
            author,
            author_handle: Some(format!("@{channel}")),
            title: None,
            text,
            created_at,
            tags: Vec::new(),
            metrics,
            links,
        });
    }

    // Telegram renders oldest->newest in DOM; keep the newest `limit` messages (newest first).
    items.reverse();
    items.truncate(limit);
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
        .cloned()
        .unwrap_or_default();

    let mut total_comments = 0usize;
    let mut items = Vec::new();
    for bm in bookmarks {
        let user = bm
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_owned();
        let comment = bm
            .get("comment")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if !comment.is_empty() {
            total_comments += 1;
        } else if comments_only {
            continue;
        }
        let timestamp = bm
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let tags: Vec<String> = bm
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let item_url = if let Some(ref e) = eid {
            format!("https://b.hatena.ne.jp/entry/{e}/comment/{user}")
        } else {
            entry_url.clone()
        };

        items.push(SocialItem {
            id: format!("{}:{}", eid.as_deref().unwrap_or("entry"), user),
            platform: "hatena".to_owned(),
            url: item_url,
            author: Some(user.clone()),
            author_handle: Some(format!("id:{user}")),
            title: None,
            text: comment,
            created_at: timestamp,
            tags,
            metrics: BTreeMap::new(),
            links: Vec::new(),
        });
    }

    items.truncate(limit);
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
// 5. Zenn / note / Qiita / Substack Public Feeds & APIs
// ---------------------------------------------------------------------------

async fn run_zenn(
    cfg: &SocialConfig,
    target: Option<&str>,
    topic: Option<&str>,
    user: Option<&str>,
    limit: usize,
) -> Result<Value, String> {
    let started = Instant::now();
    let base = resolve_base_url(cfg.base_url.as_deref(), ZENN_BASE_ENV, DEFAULT_ZENN_BASE);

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

    let client = build_http_client(cfg.timeout, cfg.direct)?;
    let (final_url, xml) = fetch_checked(
        &client,
        &feed_url,
        "application/rss+xml, application/xml, text/xml",
        cfg.max_body_bytes,
    )
    .await?;

    let mut items = parse_rss_or_atom_feed(&xml, "zenn", limit);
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

    let client = build_http_client(cfg.timeout, cfg.direct)?;
    let (final_url, xml) = fetch_checked(
        &client,
        &feed_url,
        "application/rss+xml, application/xml, text/xml",
        cfg.max_body_bytes,
    )
    .await?;

    let mut items = parse_rss_or_atom_feed(&xml, "note", limit);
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
        let mut items = parse_rss_or_atom_feed(&xml, "qiita", limit);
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
        });
    }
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
        .or_else(|| {
            std::env::var(SUBSTACK_BASE_ENV)
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
        });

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

    let mut items = parse_rss_or_atom_feed(&xml, "substack", limit);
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
}
